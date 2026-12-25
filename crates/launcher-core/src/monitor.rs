//! Polls zebrad's RPC interface in tiers while it runs, and publishes [`NodeStats`],
//! [`NodeDetails`], the [`RpcProblem`] of its failing calls, and the run's [`RpcClient`] for
//! the node's other callers. It polls while the supervisor's status is [`Phase::Starting`] or
//! [`Phase::Running`] with an RPC address, publishes `None` on every output otherwise, and
//! stops when the status sender or every receiver of every output is dropped. The first answer
//! of a starting run's tip marks the run ready ([`MonitorConfig::supervisor`]); until then, for
//! the first [`START_REPLY_WAIT`] of a start, a refused call or a cookie not written yet is no
//! RPC problem: the node is not listening yet.
//!
//! Each [`Tier`] runs apart, on its own [`Cadence`] and time limit, and keeps what it last
//! answered when it fails. Only the tip is asked until it answers; the statistics and details
//! appear once `getinfo` and `getmempoolinfo` have then come back, and only the tip's answers
//! refresh their `updated_at`. The first failed call of any tier sets the RPC problem, which
//! the next answer of the tip clears. The end of support is dated by the node's lag, once that
//! is 4 weeks or less (`end_of_support`); the peer list is no tier: PeerWatch polls it
//! ([`crate::peers`]). A running node with a health address is asked its `/ready`
//! ([`Tier::Ready`]), which is no RPC call: its failures are no RPC problem.
//!
//! While the plan of its network probes a running node ([`MonitorConfig::perf`]), a prober asks
//! its tip every tick ([`crate::perf`]), and the monitor follows what it sees ([`ProbeTip`]):
//! while the probes answer, each answer refreshes `updated_at` and ends the RPC problem, and the
//! tip tier is asked once each new block's `getblock` ended, and at least every
//! [`TIP_WHILE_PROBED`]. A failing probe, other than a missing method, changes nothing the
//! monitor publishes: the tip tier goes back to its cadence until a probe answers again. An
//! answer the monitor cannot read is logged once per run, and so are probes that keep failing,
//! whatever the failure ([`perf::KEPT_FAILING`]).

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
    EosInfo, Network, NodeDetails, NodeId, NodeStats, Phase, RpcProblem, RpcProblemKind, Status,
    ValuePool, herd::BlockRef,
};
use serde_json::json;
use tokio::sync::watch;

use crate::{
    log_span::LogSpan,
    nodes::NodeSpec,
    perf::{self, PerfLink, PerfPlan, ProbeTip, Prober, ProberConfig, tracker::index},
    rpc::{
        BlockchainInfo, DeprecationInfo, EndOfService, Info, MempoolInfo, RpcClient, RpcError,
        active_upgrade, zat_to_zec,
    },
    supervisor::{START_REPLY_WAIT, SupervisorHandle},
};

/// The JSON-RPC error code for an unknown method.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;

/// How many tiers there are.
const TIERS: usize = 5;
/// How long a call of the tip may take.
const TIP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a call of any other tier may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest between two calls of the tip while a prober's probes answer.
pub const TIP_WHILE_PROBED: Duration = Duration::from_secs(60);

/// The most a node's tip may lag its estimated height, at Mainnet target spacing, for its end
/// of support to be dated by that lag ([`eos_from`]). zebrad projects the estimate from its tip
/// block's time at target spacing, and the chain has run about 0.5 % slower than that, so the
/// date comes out early by about 0.5 % of the lag: hours at 4 weeks, but about 17 days from a
/// tip near genesis, as in a first sync.
const MAX_DATED_LAG: Duration = Duration::from_secs(28 * 24 * 60 * 60);

/// The kinds of polls, each on its own schedule ([`Cadence`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    /// `getblockchaininfo`: the tip, the sync progress and the chain's figures.
    Tip,
    /// `getinfo`: the version, the peer count (`connections`) and zebrad's own warning.
    Info,
    /// `getmempoolinfo`.
    Mempool,
    /// Once the tip says the node is on Mainnet, at most [`MAX_DATED_LAG`] behind its estimated
    /// height: `getblockchaininfo` for the heights zebrad dates its end of support from, then,
    /// once they show such a tip, `getdeprecationinfo`, its date corrected by them
    /// ([`eos_from`]).
    Eos,
    /// `GET /ready` on the health address of a [`Phase::Running`] node: [`NodeStats::ready`].
    Ready,
}

impl Tier {
    /// Every tier.
    pub const ALL: [Tier; TIERS] = [Tier::Tip, Tier::Info, Tier::Mempool, Tier::Eos, Tier::Ready];

    /// Its place in [`Tier::ALL`].
    fn index(self) -> usize {
        match self {
            Tier::Tip => 0,
            Tier::Info => 1,
            Tier::Mempool => 2,
            Tier::Eos => 3,
            Tier::Ready => 4,
        }
    }

    /// The time limit of one of its calls.
    pub fn timeout(self) -> Duration {
        match self {
            Tier::Tip => TIP_TIMEOUT,
            Tier::Info | Tier::Mempool | Tier::Eos | Tier::Ready => CALL_TIMEOUT,
        }
    }
}

/// How often each tier is polled. A tier is due its interval after its last call started,
/// however long that call took; a tier whose call is still in flight is not called again.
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
    /// may pass next time, or found no tip to date from (none, or one too far behind), is due
    /// again after [`Cadence::tip`].
    pub eos: Duration,
    /// Between two `/ready` calls.
    pub ready: Duration,
}

impl Default for Cadence {
    /// The tip every 10 s (every 2 s for the first 2 minutes of a start), `getinfo`,
    /// `getmempoolinfo` and `/ready` every minute, end of support hourly.
    fn default() -> Self {
        Cadence {
            tip: Duration::from_secs(10),
            starting: Duration::from_secs(2),
            starting_for: Duration::from_secs(2 * 60),
            info: Duration::from_secs(60),
            mempool: Duration::from_secs(60),
            eos: Duration::from_secs(60 * 60),
            ready: Duration::from_secs(60),
        }
    }
}

impl Cadence {
    /// Every tier but end of support every `every`, a start included, with the default
    /// hourly end-of-support checks.
    pub fn uniform(every: Duration) -> Self {
        Cadence {
            tip: every,
            starting: every,
            info: every,
            mempool: every,
            ready: every,
            ..Self::default()
        }
    }

    /// The time between two calls of `tier`, given the calls so far and whether the run is in
    /// its first [`Cadence::starting_for`] of starting.
    pub fn interval(&self, tier: Tier, polled: &Polled, starting: bool) -> Duration {
        match tier {
            Tier::Tip if starting => self.starting,
            Tier::Tip if polled.probing => TIP_WHILE_PROBED,
            Tier::Tip => self.tip,
            Tier::Info => self.info,
            Tier::Mempool => self.mempool,
            Tier::Eos if polled.eos_retry => self.tip,
            Tier::Eos => self.eos,
            Tier::Ready => self.ready,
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
    /// A prober asks the tip and its probes answer ([`TIP_WHILE_PROBED`]).
    probing: bool,
}

impl Polled {
    /// Notes that a call of `tier` started at `at`.
    pub fn start(&mut self, tier: Tier, at: Instant) {
        self.started[tier.index()] = Some(at);
    }

    /// Notes whether the last end-of-support check failed in a way that may pass next time, or
    /// found no tip: it is then due again after the tip's interval instead of the hour.
    pub fn retry_eos(&mut self, retry: bool) {
        self.eos_retry = retry;
    }
}

/// How the monitor polls, and where it logs.
#[derive(Clone, Debug)]
pub struct MonitorConfig {
    /// zebrad's RPC cookie file.
    pub cookie_file: PathBuf,
    /// How often each tier is polled.
    pub cadence: Cadence,
    /// The node's request counter, kept across its runs: every request of
    /// the clients the monitor makes adds to it.
    pub requests: Arc<AtomicU64>,
    /// Where the task logs: a node's runtime gives the node's spec, so the lines of a renamed
    /// node name its new id.
    pub span: LogSpan,
    /// The node's supervisor, whose starting runs the first answer of their tip marks ready
    /// ([`SupervisorHandle::mark_ready`]). A node's runtime gives it.
    pub supervisor: Option<SupervisorHandle>,
    /// Perf probing: the link every node's monitor gets, and the node's spec, whose network
    /// picks the plan and whose id the plan's probe set names. `None` never probes.
    pub perf: Option<(PerfLink, watch::Receiver<NodeSpec>)>,
}

impl MonitorConfig {
    /// Polls on `cadence`, counting the requests on a counter of its own and logging in the
    /// span current where it starts.
    pub fn new(cookie_file: PathBuf, cadence: Cadence) -> Self {
        Self {
            cookie_file,
            cadence,
            requests: Arc::default(),
            span: LogSpan::Current,
            supervisor: None,
            perf: None,
        }
    }
}

/// The monitor's outputs, all `None` while zebrad is not running.
#[derive(Clone, Debug)]
pub struct MonitorOutput {
    /// The statistics for the status strip and the dashboard, sent to the UI
    /// in its ticks. Published once the tip, `getinfo` and `getmempoolinfo`
    /// have come back, and refreshed by each answer that changes them.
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
    /// What the node's probers saw, kept across its runs ([`crate::perf`]).
    pub probe: watch::Receiver<ProbeTip>,
}

/// The sending halves of a [`MonitorOutput`].
struct Outputs {
    stats: watch::Sender<Option<NodeStats>>,
    details: watch::Sender<Option<NodeDetails>>,
    rpc_error: watch::Sender<Option<RpcProblem>>,
    rpc: watch::Sender<Option<RpcClient>>,
    probe: Arc<watch::Sender<ProbeTip>>,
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
        self.note_failure(err.to_string(), err.kind(), problem);
    }

    /// Notes a failure with `message` and `kind`: the first starts the problem, the others
    /// count on it and give it theirs.
    fn note_failure(
        &self,
        message: String,
        kind: RpcProblemKind,
        problem: &mut Option<RpcProblem>,
    ) {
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

/// Starts the polling task, which polls while zebrad runs. Must be called inside a Tokio
/// runtime.
pub fn spawn(status: watch::Receiver<Status>, mut config: MonitorConfig) -> MonitorOutput {
    let (stats_tx, stats) = watch::channel(None);
    let (details_tx, details) = watch::channel(None);
    let (rpc_error_tx, rpc_error) = watch::channel(None);
    let (rpc_tx, rpc) = watch::channel(None);
    let (probe_tx, probe) = watch::channel(ProbeTip::default());
    let outputs = Outputs {
        stats: stats_tx,
        details: details_tx,
        rpc_error: rpc_error_tx,
        rpc: rpc_tx,
        probe: Arc::new(probe_tx),
    };
    let span = std::mem::take(&mut config.span).here();
    tokio::spawn(span.instrument(run(status, config, outputs)));
    MonitorOutput {
        stats,
        details,
        rpc_error,
        rpc,
        probe,
    }
}

/// One call of a tier, in flight.
type Call = Pin<Box<dyn Future<Output = Answer> + Send>>;

/// What a call of a tier got.
enum Answer {
    Tip(Result<BlockchainInfo, RpcError>),
    Info(Result<Info, RpcError>),
    Mempool(Result<MempoolInfo, RpcError>),
    Eos(Result<EosCheck, RpcError>),
    Ready(Result<bool, RpcError>),
}

/// What an end-of-support check found.
enum EosCheck {
    /// The end of support, dated by the node's lag; `None` without one.
    Dated(Option<EosInfo>),
    /// The node has no tip yet, so zebrad dates its end of support from its highest checkpoint,
    /// which says nothing of when the node halts.
    NoTip,
    /// The node's tip is more than [`MAX_DATED_LAG`] behind its estimated height, which is then
    /// past the network's by about 0.5 % of the lag, days for a tip months or years old (17 days
    /// near genesis): a date corrected by it would be early by as much.
    FarBehind,
}

impl Answer {
    /// The tier of the call.
    fn tier(&self) -> Tier {
        match self {
            Answer::Tip(_) => Tier::Tip,
            Answer::Info(_) => Tier::Info,
            Answer::Mempool(_) => Tier::Mempool,
            Answer::Eos(_) => Tier::Eos,
            Answer::Ready(_) => Tier::Ready,
        }
    }
}

/// The state of one zebrad run: its calls, and what each tier last answered, kept while it
/// fails.
struct Run {
    /// The supervisor's run (`Status::run`).
    id: u64,
    client: RpcClient,
    /// When the monitor first saw this run starting.
    starting_since: Option<Instant>,
    polled: Polled,
    /// Each tier's call in flight, by [`Tier::index`].
    calls: [Option<Call>; TIERS],
    /// Whether a call of each tier came back in this run, answered or failed, by
    /// [`Tier::index`].
    heard: [bool; TIERS],
    /// The tip's last answer, and when it came.
    tip: Option<(BlockchainInfo, SystemTime)>,
    info: Option<Info>,
    mempool: Option<MempoolInfo>,
    /// The end of support, dated by the node's lag when it was asked.
    eos: Option<EosInfo>,
    /// The health address while the run is [`Phase::Running`].
    health: Option<SocketAddr>,
    /// Whether `/ready` last answered 200.
    ready: Option<bool>,
    /// The prober while the plan probes the run.
    prober: Option<Prober>,
    /// The prober's last probe answered, so the probes stand in for the tip's cadence
    /// ([`Polled::probing`]): not until a new prober's first answer, nor while its probes fail.
    probe_answers: bool,
    /// The node answered that it has no `getbestblockheightandhash`: the run is not probed.
    unsupported: bool,
    /// The run logged an answer to a probe that it cannot read.
    told_unreadable: bool,
    /// The run logged that its probes kept failing ([`perf::KEPT_FAILING`]).
    told_failing: bool,
    /// The block whose `getblock` the tip tier last followed.
    followed: Option<[u8; 32]>,
    /// The tip tier's last call failed: a probe's answer then neither refreshes the
    /// statistics nor ends the RPC problem, since their height and best block are the tip's.
    tip_failing: bool,
}

impl Run {
    fn new(client: RpcClient, id: u64) -> Self {
        Run {
            id,
            client,
            starting_since: None,
            polled: Polled::default(),
            calls: Default::default(),
            heard: [false; TIERS],
            tip: None,
            info: None,
            mempool: None,
            eos: None,
            health: None,
            ready: None,
            prober: None,
            probe_answers: false,
            unsupported: false,
            told_unreadable: false,
            told_failing: false,
            followed: None,
            tip_failing: false,
        }
    }

    /// Starts a prober when `plan` probes the node and it has the method, and stops it when the
    /// plan no longer does.
    fn probe(
        &mut self,
        plan: Option<(PerfPlan, NodeId, &PerfLink)>,
        tip: &Arc<watch::Sender<ProbeTip>>,
    ) {
        match plan.filter(|_| !self.unsupported) {
            Some(_) if self.prober.is_some() => {}
            Some((plan, node, link)) => {
                self.prober = Some(perf::spawn(ProberConfig {
                    rpc: self.client.clone(),
                    node,
                    run: self.id,
                    tick: plan.tick,
                    epoch: plan.epoch,
                    link: link.clone(),
                    tip: Arc::clone(tip),
                }));
                self.probe_answers = false;
            }
            None => self.prober = None,
        }
        self.polled.probing = self.prober.is_some() && self.probe_answers;
    }

    /// Follows what the prober saw. An answer lets the probes stand in for the tip's cadence
    /// and, while the tip tier's last call answered, refreshes the statistics' `updated_at` and
    /// ends the RPC problem: a tip that keeps failing leaves its height frozen, which must not
    /// read as fresh; a block whose `getblock`
    /// ended makes the tip due, so `getblockchaininfo` comes after the `getblock`, not beside it.
    /// A failure changes nothing it publishes: the tip tier goes back to its cadence, and its
    /// answers keep the statistics fresh and its failures are the RPC problem. The first answer of
    /// the run that cannot be read is logged at `warn`, with what was wrong, and so are the run's
    /// probes once they kept failing, whatever the failure ([`perf::KEPT_FAILING`] in a row): no
    /// record or figure shows a node whose probes never answer.
    fn follow(&mut self, tip: &ProbeTip, problem: &mut Option<RpcProblem>, out: &Outputs) {
        if tip.unsupported {
            tracing::info!("zebrad has no getbestblockheightandhash: it is left out of perf");
            self.unsupported = true;
            return;
        }
        // Only a run with a prober follows one.
        self.probe_answers = tip.failing.is_none();
        self.polled.probing = self.probe_answers;
        match &tip.failing {
            Some(failure) => {
                let unreadable = matches!(
                    failure.kind,
                    RpcProblemKind::Invalid | RpcProblemKind::TooLarge
                );
                let kept_failing = failure.in_a_row >= perf::KEPT_FAILING;
                if unreadable && !self.told_unreadable {
                    self.told_unreadable = true;
                    tracing::warn!(
                        what = %failure.message,
                        "zebrad's answer to getbestblockheightandhash cannot be read: perf has \
                         none of its blocks while the probes back off, and its tip is polled as \
                         usual"
                    );
                } else if kept_failing && !self.told_failing {
                    self.told_failing = true;
                    tracing::warn!(
                        what = %failure.message,
                        in_a_row = failure.in_a_row,
                        "zebrad's getbestblockheightandhash keeps failing: perf has none of its \
                         blocks while the probes back off, and its tip is polled as usual"
                    );
                } else {
                    tracing::debug!(failure.message, "probing zebrad's tip failed");
                }
                return;
            }
            None => {
                if !self.tip_failing {
                    if problem.take().is_some() {
                        out.rpc_error.send_replace(None);
                    }
                    if let Some((_, at)) = &mut self.tip {
                        *at = SystemTime::now();
                    }
                }
                if tip.block_done && self.followed != Some(tip.hash) {
                    self.followed = Some(tip.hash);
                    self.polled.started[Tier::Tip.index()] = None;
                }
            }
        }
        self.publish(out);
    }

    /// The tiers this run polls: only the tip until it has answered, so no other call fails
    /// while the node does not answer yet, and end of support only once the tip says Mainnet,
    /// where it is enforced, with a tip it can be dated from ([`datable`]), and `/ready` only
    /// with a health address.
    fn tiers(&self) -> impl Iterator<Item = Tier> + use<> {
        let answered = self.tip.is_some();
        let eos = self.tip.as_ref().is_some_and(|(chain, _)| {
            chain.chain == "main" && datable(chain.blocks, chain.estimated_height)
        });
        let health = self.health.is_some();
        Tier::ALL.into_iter().filter(move |tier| match tier {
            Tier::Tip => true,
            Tier::Info | Tier::Mempool => answered,
            Tier::Eos => eos,
            Tier::Ready => health,
        })
    }

    /// Starts a call of each tier that is due at `now` and has none in flight.
    fn start_due(&mut self, cadence: &Cadence, now: Instant, starting: bool) {
        for tier in self.tiers() {
            if self.calls[tier.index()].is_none() && cadence.due(tier, &self.polled, now, starting)
            {
                self.polled.start(tier, now);
                self.calls[tier.index()] = Some(self.call(tier, tier.timeout()));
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
            Tier::Ready => {
                let health = self
                    .health
                    .expect("Run::tiers polls /ready only with an address");
                Box::pin(async move { Answer::Ready(client.ready(health, timeout).await) })
            }
        }
    }

    /// Keeps what `answer` brought, or notes its failure, then publishes what changed.
    ///
    /// The statistics and details are first published once `getinfo` has answered (or has no
    /// such method) and `getmempoolinfo`, asked once the tip answered, has come back: so they
    /// do not show 0 peers before `getinfo` answers, or while it fails. End of support comes when it comes. With `hold_back`, a
    /// tip refused, or without a cookie yet, is no problem.
    fn apply(
        &mut self,
        answer: Answer,
        problem: &mut Option<RpcProblem>,
        out: &Outputs,
        hold_back: bool,
    ) {
        // A `getinfo` that failed would publish 0 peers and no version as if zebrad said so;
        // one without the method never answers, and its statistics go out without them.
        let heard = match &answer {
            Answer::Info(Err(RpcError::Rpc { code, .. })) => *code == METHOD_NOT_FOUND,
            Answer::Info(Err(_)) => false,
            _ => true,
        };
        self.heard[answer.tier().index()] |= heard;
        if let Answer::Tip(result) = &answer {
            self.tip_failing = result.is_err();
        }
        match answer {
            Answer::Tip(Ok(chain)) => {
                self.tip = Some((chain, SystemTime::now()));
                if problem.take().is_some() {
                    out.rpc_error.send_replace(None);
                }
            }
            Answer::Info(Ok(info)) => self.info = Some(info),
            Answer::Mempool(Ok(mempool)) => self.mempool = Some(mempool),
            Answer::Ready(Ok(ready)) => self.ready = Some(ready),
            Answer::Ready(Err(err)) => tracing::debug!(%err, "asking zebrad's /ready failed"),
            Answer::Eos(Ok(EosCheck::Dated(eos))) => {
                self.polled.retry_eos(false);
                self.eos = eos;
            }
            // No date to keep for an hour, and nothing wrong: asked again after the tip's
            // interval, once the tip is close enough (`tiers`), and the run keeps what it had.
            Answer::Eos(Ok(EosCheck::NoTip | EosCheck::FarBehind)) => self.polled.retry_eos(true),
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
            Answer::Tip(Err(err))
                if hold_back
                    && (matches!(err.kind(), RpcProblemKind::Refused | RpcProblemKind::Cookie)
                        || (self.tip.is_none() && err.kind() == RpcProblemKind::Status(401))) =>
            {
                tracing::debug!(%err, "zebrad's RPC does not answer yet");
            }
            Answer::Tip(Err(err)) => out.failed(Tier::Tip, &err, problem),
            Answer::Info(Err(err)) => out.failed(Tier::Info, &err, problem),
            Answer::Mempool(Err(err)) => out.failed(Tier::Mempool, &err, problem),
        }
        self.publish(out);
    }

    /// Publishes the statistics and details, once `getinfo` and `getmempoolinfo` have come
    /// back.
    fn publish(&self, out: &Outputs) {
        if !(self.heard[Tier::Info.index()] && self.heard[Tier::Mempool.index()]) {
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
            ready: self.ready,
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

/// Resolves once the plan of the node's network changes; never without perf probing.
async fn plan_changed(perf: &mut Option<(PerfLink, watch::Receiver<NodeSpec>)>) {
    if let Some((link, spec)) = perf {
        let network = spec.borrow().network;
        if link.plans[index(network)].changed().await.is_ok() {
            return;
        }
    }
    std::future::pending().await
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
fn next_answer(calls: &mut [Option<Call>; TIERS]) -> impl Future<Output = Answer> + '_ {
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

/// The monitor task.
async fn run(mut status: watch::Receiver<Status>, config: MonitorConfig, out: Outputs) {
    let cadence = config.cadence;
    let mut current: Option<Run> = None;
    let mut problem: Option<RpcProblem> = None;
    let mut perf = config.perf.clone();
    let mut probe = out.probe.subscribe();
    loop {
        let (rpc_addr, starting, run_id, health) = {
            let status = status.borrow_and_update();
            match status.phase {
                Phase::Starting => (status.rpc_addr, true, status.run, None),
                Phase::Running => (status.rpc_addr, false, status.run, status.health_addr),
                _ => (None, false, status.run, None),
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

        // Keep the run for the same address and supervisor run; anything else is a new run.
        let run = match current.take() {
            Some(run) if run.client.addr() == addr && run.id == run_id => current.insert(run),
            _ => {
                let requests = Arc::clone(&config.requests);
                let client = RpcClient::counted(addr, config.cookie_file.clone(), requests);
                out.rpc.send_replace(Some(client.clone()));
                // An earlier run's probe failures do not hold this one out of its probe set,
                // which may not probe it to clear them.
                out.probe.send_if_modified(|tip| {
                    (tip.failing, tip.unsupported) = (None, false);
                    false
                });
                current.insert(Run::new(client, run_id))
            }
        };
        run.health = health;
        let plan = perf
            .as_mut()
            .filter(|_| !starting)
            .and_then(|(link, spec)| {
                let spec = spec.borrow();
                let plan = link.plans[index(spec.network)].borrow_and_update().clone();
                plan.probes(&spec.id)
                    .then(|| (plan, spec.id.clone(), &*link))
            });
        if run.prober.is_none() {
            // Written by an earlier prober, which no longer runs: no wake for the next one.
            probe.mark_unchanged();
        }
        run.probe(plan, &out.probe);

        let now = Instant::now();
        // From when the monitor first sees the run starting: the tip is polled more often in
        // its first moments, and a node not listening yet is no problem for a while.
        let starting_for =
            starting.then(|| now.saturating_duration_since(*run.starting_since.get_or_insert(now)));
        let fast = starting_for.is_some_and(|age| age < cadence.starting_for);
        let hold_back = starting_for.is_some_and(|age| age < START_REPLY_WAIT);
        run.start_due(&cadence, now, fast);
        let wait = run.until_next(&cadence, now, fast);
        tokio::select! {
            answer = next_answer(&mut run.calls) => {
                let ready = starting && matches!(answer, Answer::Tip(Ok(_)));
                run.apply(answer, &mut problem, &out, hold_back);
                if ready && let Some(supervisor) = &config.supervisor {
                    // Fails only once the supervisor has ended, and this task with it.
                    let _ = supervisor.mark_ready(run_id).await;
                }
            }
            () = tokio::time::sleep(wait) => {}
            Ok(()) = probe.changed(), if run.prober.is_some() => {
                let tip = probe.borrow_and_update().clone();
                run.follow(&tip, &mut problem, &out);
            }
            () = plan_changed(&mut perf) => {}
            changed = status.changed() => if changed.is_err() { return },
            () = out.closed() => return,
        }
    }
}

/// The node's end of support: `getdeprecationinfo` dated by the node's lag ([`eos_from`]) from
/// the heights of a `getblockchaininfo` asked right before, so zebrad dates from that tip or a
/// later one and the date is at worst a few blocks early. Without a tip (an estimated height of
/// 0) zebrad dates from its highest checkpoint, a height Zeal does not know: [`EosCheck::NoTip`],
/// without asking. Asked the other way round, a tip that came between the calls would have had
/// the checkpoint's date corrected from height 0, years early. A tip more than
/// [`MAX_DATED_LAG`] behind its estimated height is [`EosCheck::FarBehind`], also without
/// asking: the tip's last poll let the check be made ([`Run::tiers`]), but this answer may be
/// the first with a tip, a first sync's genesis block.
async fn end_of_support(client: &RpcClient, timeout: Duration) -> Result<EosCheck, RpcError> {
    let chain: BlockchainInfo = client
        .call_timeout("getblockchaininfo", json!([]), timeout)
        .await?;
    if chain.estimated_height == 0 {
        return Ok(EosCheck::NoTip);
    }
    if !datable(chain.blocks, chain.estimated_height) {
        return Ok(EosCheck::FarBehind);
    }
    let info: DeprecationInfo = client
        .call_timeout("getdeprecationinfo", json!([]), timeout)
        .await?;
    let at = SystemTime::now();
    Ok(EosCheck::Dated(info.end_of_service.map(|end_of_service| {
        eos_from(&end_of_service, chain.blocks, chain.estimated_height, at)
    })))
}

/// zebrad's end of support, dated from its own tip `blocks`, moved earlier by the Mainnet
/// target spacing of the blocks up to `estimated_height`, about where the network is for a tip
/// that is [`datable`]. The correction never moves the date before `at`, when zebrad answered;
/// a date zebrad itself gives before then stays.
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

/// Whether a tip at `blocks` lags its `estimated_height` by [`MAX_DATED_LAG`] or less, at
/// Mainnet target spacing, so [`eos_from`] can date its end of support. Without a tip zebrad
/// answers 0 for both, which passes: [`end_of_support`] then finds no tip.
fn datable(blocks: u64, estimated_height: u64) -> bool {
    // zebrad's heights are u32s; a larger one is no height of a real chain.
    let height = |height: u64| u32::try_from(height).unwrap_or(u32::MAX);
    let lag = spacing::duration_between(Network::Mainnet, height(blocks), height(estimated_height));
    lag <= MAX_DATED_LAG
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
        net::{Ipv4Addr, SocketAddr},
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
    }

    /// A run of a node at a made-up address, and the receiver of its statistics.
    fn run_and_outputs() -> (Run, Outputs, watch::Receiver<Option<NodeStats>>) {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 1));
        let client = RpcClient::new(addr, PathBuf::from("/nonexistent/.cookie"));
        let (stats, stats_rx) = watch::channel(None);
        let outputs = Outputs {
            stats,
            details: watch::channel(None).0,
            rpc_error: watch::channel(None).0,
            rpc: watch::channel(None).0,
            probe: Arc::new(watch::channel(ProbeTip::default()).0),
        };
        (Run::new(client, 1), outputs, stats_rx)
    }

    /// The call in flight of `answer`'s tier comes back with it, as from `next_answer`.
    fn come_back(run: &mut Run, answer: Answer, problem: &mut Option<RpcProblem>, out: &Outputs) {
        let tier = answer.tier();
        let call = run.calls[tier.index()].take();
        assert!(call.is_some(), "{tier:?} has a call in flight");
        run.apply(answer, problem, out, false);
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

    /// Only the tip is asked until it answers, as before zebrad writes its cookie; then
    /// `getinfo` and `getmempoolinfo` are asked at once, and the first statistics wait for both
    /// to come back. Before, a cookie written late gave 0 peers and no version until `getinfo`
    /// was asked again a minute later.
    #[test]
    fn the_first_statistics_wait_for_getinfo_and_getmempoolinfo_once_the_tip_answers() {
        let cadence = Cadence::default();
        let t0 = Instant::now();
        let later = t0 + cadence.tip;
        let p = &mut None;
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        for tier in [Tier::Info, Tier::Mempool, Tier::Eos] {
            assert!(run.calls[tier.index()].is_none(), "{tier:?} is not asked");
        }
        let no_cookie = RpcError::Cookie {
            path: PathBuf::from("/nonexistent/.cookie"),
            source: std::io::ErrorKind::NotFound.into(),
        };
        come_back(&mut run, Answer::Tip(Err(no_cookie)), p, &out);
        run.start_due(&cadence, later, false);
        come_back(&mut run, tip(), p, &out);
        assert_eq!(*stats.borrow(), None, "getinfo has not answered");
        run.start_due(&cadence, later, false);
        come_back(&mut run, info(), p, &out);
        assert_eq!(*stats.borrow(), None, "getmempoolinfo has not come back");
        let not_ready = RpcError::Rpc {
            code: -32000,
            message: "not ready".into(),
        };
        come_back(&mut run, Answer::Mempool(Err(not_ready)), p, &out);
        let first = stats.borrow().clone().expect("both came back");
        assert_eq!(first.peers, 8);
        assert_eq!(first.zebrad_version, "7.0.0");
        assert_eq!(first.mempool_transactions, 0, "the mempool failed");
    }

    /// A `getinfo` that fails publishes no statistics, which would show 0 peers and no version
    /// as if zebrad said so; the first one that answers does. A zebrad without the method never
    /// will: its statistics go out without them.
    #[test]
    fn a_failed_getinfo_publishes_no_peer_count() {
        let cadence = Cadence::default();
        let t0 = Instant::now();
        let p = &mut None;
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        come_back(&mut run, tip(), p, &out);
        run.start_due(&cadence, t0, false);
        come_back(&mut run, mempool(), p, &out);
        come_back(
            &mut run,
            Answer::Info(Err(RpcError::EmptyResponse)),
            p,
            &out,
        );
        assert_eq!(*stats.borrow(), None, "getinfo failed");
        run.start_due(&cadence, t0 + cadence.info, false);
        come_back(&mut run, info(), p, &out);
        assert_eq!(stats.borrow().as_ref().map(|s| s.peers), Some(8));

        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        come_back(&mut run, tip(), p, &out);
        run.start_due(&cadence, t0, false);
        come_back(&mut run, mempool(), p, &out);
        let missing = RpcError::Rpc {
            code: METHOD_NOT_FOUND,
            message: "method not found".into(),
        };
        come_back(&mut run, Answer::Info(Err(missing)), p, &out);
        assert_eq!(stats.borrow().as_ref().map(|s| s.height), Some(100));
    }

    /// Early in a start, a tip without a cookie yet (or refused) is no RPC problem: zebrad is not
    /// listening yet. Later, or for any other failure, it is.
    #[test]
    fn a_node_not_listening_early_in_a_start_is_no_problem() {
        let (mut run, out, _stats) = run_and_outputs();
        let p = &mut None;
        let no_cookie = || {
            Answer::Tip(Err(RpcError::Cookie {
                path: PathBuf::from("/nonexistent/.cookie"),
                source: std::io::ErrorKind::NotFound.into(),
            }))
        };
        run.apply(no_cookie(), p, &out, true);
        assert!(p.is_none(), "held back: {p:?}");
        run.apply(Answer::Tip(Err(RpcError::EmptyResponse)), p, &out, true);
        assert_eq!(p.as_ref().map(|p| p.kind), Some(RpcProblemKind::Empty));
        *p = None;
        run.apply(no_cookie(), p, &out, false);
        assert_eq!(p.as_ref().map(|p| p.kind), Some(RpcProblemKind::Cookie));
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
        // The tip says Mainnet: the check is due at once, with getinfo and getmempoolinfo.
        run.start_due(&cadence, t0, false);
        come_back(&mut run, info(), p, &out);
        come_back(&mut run, mempool(), p, &out);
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

    /// While probed and its probes answer, the tip is asked every minute, and once after each
    /// new block's `getblock` ended, and each answer refreshes `updated_at` and ends the RPC
    /// problem. A failing probe changes none of that (M6: zebrad 8.0.0's answer, which Zeal could
    /// not read, cost every 1-minute row its `rd` and flapped `rpc_error` on healthy nodes): the
    /// tip goes back to its 10 s cadence, whose answers and failures count as ever, until a probe
    /// answers again. A node without the method is probed no more.
    #[test]
    fn a_probed_run_follows_its_prober() {
        let cadence = Cadence::default();
        let t0 = Instant::now();
        let p = &mut None;
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        come_back(&mut run, tip(), p, &out);
        run.start_due(&cadence, t0, false);
        come_back(&mut run, info(), p, &out);
        come_back(&mut run, mempool(), p, &out);
        // As `Run::probe` leaves it once a prober's probes answer.
        run.polled.probing = true;
        let answering = ProbeTip {
            hash: [6; 32],
            ..ProbeTip::default()
        };
        run.follow(&answering, p, &out);
        assert!(!cadence.due(Tier::Tip, &run.polled, t0 + cadence.tip, false));
        assert!(cadence.due(Tier::Tip, &run.polled, t0 + TIP_WHILE_PROBED, false));
        let first = stats.borrow().clone().expect("published").updated_at;
        // The tip tier last answered a minute ago: only the probes keep the statistics fresh.
        let old = first - TIP_WHILE_PROBED;
        run.tip.as_mut().expect("the tip answered").1 = old;
        run.publish(&out);
        let published = stats.borrow().clone();

        let failing = |kind, in_a_row| ProbeTip {
            failing: Some(crate::perf::ProbeFailure {
                kind,
                message: "unexpected RPC response: invalid type: sequence".into(),
                in_a_row,
            }),
            ..answering.clone()
        };
        // The last has kept failing, which is logged once and changes nothing more.
        for (kind, in_a_row) in [
            (RpcProblemKind::Invalid, 1),
            (RpcProblemKind::Timeout, 2),
            (RpcProblemKind::Rpc(-32603), perf::KEPT_FAILING),
        ] {
            run.follow(&failing(kind, in_a_row), p, &out);
            assert_eq!(*p, None, "a failing probe is no RPC problem: {kind:?}");
            assert_eq!(*out.rpc_error.borrow(), None, "{kind:?}");
            assert_eq!(
                *stats.borrow(),
                published,
                "nor refreshes anything: {kind:?}"
            );
            assert!(
                cadence.due(Tier::Tip, &run.polled, t0 + cadence.tip, false),
                "the tip is polled on its cadence again: {kind:?}"
            );
        }
        // The usual polls go on: their answers refresh the statistics and their failures are
        // the problem, which a failing probe leaves as it is and the tip's next answer ends.
        let t1 = t0 + cadence.info;
        run.start_due(&cadence, t1, false);
        come_back(&mut run, tip(), p, &out);
        let polled = stats.borrow().clone().expect("published").updated_at;
        assert!(polled >= first, "the tip's answer refreshes updated_at");
        let refused = RpcError::Rpc {
            code: -32000,
            message: "busy".into(),
        };
        come_back(&mut run, Answer::Info(Err(refused)), p, &out);
        let problem = p.clone();
        assert_eq!(
            problem.as_ref().map(|p| p.kind),
            Some(RpcProblemKind::Rpc(-32000))
        );
        run.follow(&failing(RpcProblemKind::Invalid, 1), p, &out);
        assert_eq!(*p, problem, "a failing probe leaves the problem as it is");
        assert_eq!(*out.rpc_error.borrow(), problem);
        come_back(&mut run, mempool(), p, &out);
        run.start_due(&cadence, t1 + cadence.tip, false);
        come_back(&mut run, tip(), p, &out);
        assert_eq!(*p, None, "the tip's answer ends it");
        run.tip.as_mut().expect("the tip answered").1 = old;

        let again = ProbeTip {
            hash: [7; 32],
            ..ProbeTip::default()
        };
        run.follow(&again, p, &out);
        let refreshed = stats.borrow().clone().expect("published").updated_at;
        assert!(
            refreshed >= first,
            "the probe's answer refreshes updated_at"
        );
        assert!(
            !cadence.due(Tier::Tip, &run.polled, t1 + cadence.tip * 2, false),
            "the probes stand in for the tip's cadence again"
        );
        let done = ProbeTip {
            block_done: true,
            ..again
        };
        run.follow(&done, p, &out);
        assert!(
            cadence.due(Tier::Tip, &run.polled, t0, false),
            "after the getblock"
        );
        run.start_due(&cadence, t0, false);
        come_back(&mut run, tip(), p, &out);
        run.follow(&done, p, &out);
        assert!(
            !cadence.due(Tier::Tip, &run.polled, t0, false),
            "once per block"
        );

        let unsupported = ProbeTip {
            unsupported: true,
            ..ProbeTip::default()
        };
        run.follow(&unsupported, p, &out);
        assert!(run.unsupported);
    }

    /// Sends each event of this thread as one line: its level, then its fields, `name=value`.
    struct Lines(std::sync::mpsc::Sender<String>);

    struct Line(String);

    impl tracing::field::Visit for Line {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0 += &format!(" {}={value:?}", field.name());
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut line = Line(event.metadata().level().to_string());
            event.record(&mut line);
            let _ = self.0.send(line.0);
        }
    }

    /// The lines logged while two [`Run`]s each follow `tips`, one list per try, the last list a
    /// try with a warning in it, or the third.
    fn follow_logs(tips: &[&ProbeTip]) -> Vec<Vec<String>> {
        use tracing_subscriber::layer::SubscriberExt;
        let (tx, rx) = std::sync::mpsc::channel();
        let guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(Lines(tx)));
        // As in peers.rs's log test: a second dispatcher, idle, has every callsite ask each one
        // registered, and a run that misses a line, as another test's thread registered its
        // callsite meanwhile, rebuilds the interest cache and runs again, up to 3 times.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let mut runs: Vec<Vec<String>> = Vec::new();
        for _ in 0..3 {
            tracing::callsite::rebuild_interest_cache();
            for _ in 0..2 {
                let (mut run, out, _stats) = run_and_outputs();
                for tip in tips {
                    run.follow(tip, &mut None, &out);
                }
            }
            let lines: Vec<String> = rx.try_iter().collect();
            let warned = lines.iter().any(|line| line.starts_with("WARN"));
            runs.push(lines);
            if warned {
                break;
            }
        }
        drop(guard);
        runs
    }

    /// The warnings among `lines`.
    fn warns(lines: &[String]) -> Vec<String> {
        let warn = |line: &&String| line.starts_with("WARN");
        lines.iter().filter(warn).cloned().collect()
    }

    /// A failed probe's [`ProbeTip`], the `in_a_row`th failure in a row.
    fn failing(kind: RpcProblemKind, message: &str, in_a_row: u32) -> ProbeTip {
        ProbeTip {
            failing: Some(crate::perf::ProbeFailure {
                kind,
                message: message.into(),
                in_a_row,
            }),
            ..ProbeTip::default()
        }
    }

    /// An answer to a probe that the monitor cannot read is logged at `warn` once per run, with
    /// what was wrong; the same again, and any other failure, at `debug` only, until the probes
    /// have kept failing ([`perf::KEPT_FAILING`]). In M6 zebrad 8.0.0's answers failed 64 times
    /// a minute with nothing logged at `info`.
    #[test]
    fn an_unreadable_probe_answer_is_logged_once_per_run() {
        let wrong = "unexpected RPC response: invalid type: sequence, expected a borrowed string";
        let unreadable = |in_a_row| failing(RpcProblemKind::Invalid, wrong, in_a_row);
        let timeout = failing(RpcProblemKind::Timeout, "the probe timed out", 2);
        let runs = follow_logs(&[&unreadable(1), &timeout, &unreadable(3), &unreadable(4)]);
        let last = warns(runs.last().expect("a run"));
        assert_eq!(last.len(), 2, "once per run: {runs:?}");
        assert!(last.iter().all(|line| line.contains(wrong)), "{last:?}");
        assert!(runs.iter().all(|lines| warns(lines).len() <= 2), "{runs:?}");
    }

    /// Probes that keep failing, whatever the failure, are logged at `warn` once per run, at the
    /// [`perf::KEPT_FAILING`]th failure in a row, when they have backed off to about one a
    /// minute; the ones before and after at `debug` only. Before, a node that answered every
    /// probe with an error code other than `-32601` (say `-32603`, from a later zebrad or
    /// Zakura), an HTTP status or an empty answer, or let every probe time out, logged nothing
    /// at `info` or above, and perf had none of its blocks, as in M6.
    #[test]
    fn probes_that_keep_failing_are_logged_once_per_run() {
        let message = "RPC error -32000: not ready";
        let tips: Vec<ProbeTip> = (1..=perf::KEPT_FAILING + 2)
            .map(|in_a_row| failing(RpcProblemKind::Rpc(-32000), message, in_a_row))
            .collect();
        let runs = follow_logs(&tips.iter().collect::<Vec<_>>());
        let last = warns(runs.last().expect("a run"));
        assert_eq!(last.len(), 2, "once per run: {runs:?}");
        let at = format!("in_a_row={}", perf::KEPT_FAILING);
        assert!(
            last.iter()
                .all(|line| line.contains(message) && line.contains(&at)),
            "{last:?}"
        );
        assert!(runs.iter().all(|lines| warns(lines).len() <= 2), "{runs:?}");
    }

    /// A probe's answer does not stand in for a tip that keeps failing (review wave R7): the
    /// statistics' height is the tip's, so `updated_at` stays and so does the RPC problem,
    /// until the tip answers again.
    #[test]
    fn a_probe_answer_does_not_freshen_a_failing_tip() {
        let cadence = Cadence::default();
        let t0 = Instant::now();
        let p = &mut None;
        let (mut run, out, stats) = run_and_outputs();
        run.start_due(&cadence, t0, false);
        come_back(&mut run, tip(), p, &out);
        run.start_due(&cadence, t0, false);
        come_back(&mut run, info(), p, &out);
        come_back(&mut run, mempool(), p, &out);
        let old = stats.borrow().clone().expect("published").updated_at - TIP_WHILE_PROBED;
        run.tip.as_mut().expect("the tip answered").1 = old;

        let t1 = t0 + cadence.info;
        run.start_due(&cadence, t1, false);
        let busy = RpcError::Rpc {
            code: -32000,
            message: "busy".into(),
        };
        come_back(&mut run, Answer::Tip(Err(busy)), p, &out);
        let problem = p.clone();
        assert!(problem.is_some(), "the tip's failure is the problem");
        let answering = ProbeTip {
            hash: [6; 32],
            ..ProbeTip::default()
        };
        run.follow(&answering, p, &out);
        assert_eq!(*p, problem, "a probe's answer leaves the problem");
        assert_eq!(
            stats.borrow().clone().expect("published").updated_at,
            old,
            "nor refreshes a frozen tip"
        );

        // The probes answer, so the tip is asked once a minute.
        run.start_due(&cadence, t1 + TIP_WHILE_PROBED, false);
        come_back(&mut run, tip(), p, &out);
        assert_eq!(*p, None, "the tip's answer ends it");
        run.tip.as_mut().expect("the tip answered").1 = old;
        run.follow(&answering, p, &out);
        assert!(
            stats.borrow().clone().expect("published").updated_at > old,
            "then the probes keep it fresh again"
        );
    }

    /// A new run's prober forgets what its node's last prober saw: after a run without
    /// `getbestblockheightandhash`, an upgraded node whose first probe fails is still probed.
    /// The failure is no RPC problem, and the tip keeps its cadence.
    #[tokio::test]
    async fn a_new_prober_forgets_the_last_runs_missing_method() {
        let (mut run, out, _stats) = run_and_outputs();
        out.probe.send_replace(ProbeTip {
            unsupported: true,
            ..ProbeTip::default()
        });
        let mut probe = out.probe.subscribe();
        let (link, _ends) = perf::link();
        let node = NodeId::new("a").expect("a valid id");
        let plan = PerfPlan {
            measure: true,
            probe: Arc::new([node.clone()].into()),
            ..PerfPlan::off()
        };
        let probed = || Some((plan.clone(), node.clone(), &link));
        run.probe(probed(), &out.probe);
        // The made-up address has no cookie: the first probe fails.
        let woke = tokio::time::timeout(Duration::from_secs(5), probe.changed()).await;
        woke.expect("the first probe ends")
            .expect("the monitor holds the sender");
        let tip = probe.borrow_and_update().clone();
        let p = &mut None;
        run.follow(&tip, p, &out);
        assert!(tip.failing.is_some(), "{tip:?}");
        assert!(p.is_none(), "the failure is no problem: {tip:?}");
        assert!(!run.unsupported, "{tip:?}");
        run.probe(probed(), &out.probe);
        assert!(run.prober.is_some(), "still probed");
        let cadence = Cadence::default();
        let now = Instant::now();
        run.polled.start(Tier::Tip, now);
        assert!(cadence.due(Tier::Tip, &run.polled, now + cadence.tip, false));
    }

    /// A node far behind, as in a first sync, is not asked its end of support (bugs-sweep-4
    /// V13). zebrad projects its estimated height from the tip block's time at target spacing,
    /// and the chain has run slower than that: from a tip at NU5 (1,687,104) the estimate,
    /// 3,704,500, is 8 days of 25 s blocks past the network's 3,677,000 and past a halt at
    /// 3,700,000. The date corrected by it was clamped to the answer, "End of support
    /// reached", for a node with about 5.6 days to go. Up to 4 weeks behind (32,256 blocks at
    /// 75 s) the check is made.
    #[test]
    fn a_node_far_behind_is_not_asked_its_end_of_support() {
        let tip = |blocks: u64, estimated_height: u64| {
            Answer::Tip(Ok(serde_json::from_value(json!({
                "blocks": blocks,
                "estimatedheight": estimated_height,
                "verificationprogress": 0.5,
                "chain": "main",
            }))
            .expect("the fields getblockchaininfo needs")))
        };
        let asks_eos = |run: &Run| run.tiers().any(|tier| tier == Tier::Eos);
        let (mut run, out, _stats) = run_and_outputs();
        let p = &mut None;
        run.apply(tip(1_687_104, 3_704_500), p, &out, false);
        assert!(!asks_eos(&run), "a first sync's tip at NU5");
        run.apply(tip(3_000_000, 3_032_256), p, &out, false);
        assert!(asks_eos(&run), "4 weeks behind");
        run.apply(tip(3_000_000, 3_032_257), p, &out, false);
        assert!(!asks_eos(&run), "a block more");
        // Without a tip zebrad estimates no height: asked, and the check finds no tip.
        run.apply(tip(0, 0), p, &out, false);
        assert!(asks_eos(&run), "no tip yet");
    }

    #[tokio::test]
    async fn the_monitor_runs_until_every_output_is_dropped() {
        let (_status_tx, status_rx) = watch::channel(Status::default());
        let MonitorOutput {
            stats,
            details,
            rpc_error,
            rpc,
            probe: _,
        } = spawn(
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
