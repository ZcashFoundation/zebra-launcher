//! The dashboard: the gated end-of-support banners, the status card (health verdict and sync
//! progress), the range row, the six stat tiles, the two charts, the Resources card, the
//! activity row (recent problems, this run, peers), the node and chain details and the Grafana
//! line, in the page specification's order. The cards live in the `dashboard/` modules; this
//! file holds the signals they share, the chart data and the page order. Every slot but the
//! Resources card renders in every state: loading, running, stopped and refetching replace
//! values in place; the card appears with the node's first sample. While the page shows a
//! running node in a visible window it asks for the node's peer list every
//! [`PEERS_INTERVAL`]: nothing else asks for it. While it is on screen in a visible window it
//! asks for the node's and the computer's series of the stored history every
//! [`SERIES_INTERVAL`], which its charts and sparklines draw ([`crate::series`]).

mod activity;
mod details;
pub(crate) mod resources;
mod status_card;
pub(crate) mod tiles;

use std::time::{Duration, SystemTime};

use launcher_types::{
    EOS_WARNING_WINDOW, EosInfo, ExitClass, NodeDetails, NodeId, NodeInfo, NodeKind, PeerInfo,
    Phase, at_tip_behind, eos_within,
    history::{SeriesKind, SeriesReply, Span},
    metrics::names,
};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::{AppState, Tab},
    backend,
    charts::{ChartData, Range, Series, line_chart::LineChart},
    clock,
    components::{
        icons::{check_icon, clock_icon, cross_icon, info_icon, warning_icon},
        updates::CheckForUpdate,
    },
    format::{local_date_short, named, relative},
    health::{
        Action, HealthInput, ResourceInput, Verdict, checkpoint_at_work, eos_advice, health_verdict,
    },
    metrics_history::MetricsHistory,
    node_state::NodeState,
    pages::overview::AlertList,
    series::{self, DashSeries, Line, Of, SERIES_INTERVAL, span_of},
    stats_history::{Sample, StatsHistory},
};
use launcher_types::thousands;

use self::{
    activity::ActivityRow, details::Details, resources::ResourcesCard, status_card::StatusCard,
    tiles::RangeRow, tiles::Tiles,
};

/// How often the Dashboard asks for the shown node's peer list (`get_node_peers`): PeerWatch
/// answers from the list it polls once a minute, so a shorter interval would bring the same.
pub(crate) const PEERS_INTERVAL: Duration = Duration::from_secs(60);

/// The icons a state is carried by, beside its word; the status colour sits on the icon. The
/// info mark explains (nothing to fix) and wears no status colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Icon {
    Check,
    Clock,
    Warning,
    Cross,
    Info,
}

impl Icon {
    pub fn view(self) -> AnyView {
        match self {
            Icon::Check => check_icon().into_any(),
            Icon::Clock => clock_icon().into_any(),
            Icon::Warning => warning_icon().into_any(),
            Icon::Cross => cross_icon().into_any(),
            Icon::Info => info_icon().into_any(),
        }
    }

    /// The class that colours the icon by what it means, as the insight cards do.
    pub fn tone_class(self) -> &'static str {
        match self {
            Icon::Check => "insight-tone-good",
            Icon::Clock => "insight-tone-neutral",
            Icon::Warning => "insight-tone-warning",
            Icon::Cross => "insight-tone-critical",
            Icon::Info => "insight-tone-info",
        }
    }
}

/// The numbers the page reads from the newest snapshot of zebrad's metrics page, through
/// [`MetricsHistory`]'s accessors (a gauge the snapshot lacks, or a non-finite value, is
/// `None`), kept while zebrad is stopped.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MetricsFacts {
    pub at: SystemTime,
    pub disk_bytes: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub mempool_bytes: Option<u64>,
    pub ready_peers: Option<u64>,
    pub unready_peers: Option<u64>,
    pub obsolete_refused: Option<u64>,
    pub handshake_failures: Option<u64>,
    pub checkpoint_height: Option<u64>,
    pub chain_count: Option<u64>,
}

impl MetricsFacts {
    /// The facts of the history's newest snapshot; `None` before the first one.
    pub fn from_history(history: &MetricsHistory) -> Option<Self> {
        Some(MetricsFacts {
            at: history.latest()?.at,
            disk_bytes: history.disk_bytes(),
            memory_bytes: history.memory_bytes(),
            mempool_bytes: history.mempool_bytes(),
            ready_peers: history.ready_peers(),
            unready_peers: history.unready_peers(),
            obsolete_refused: history.obsolete_refused(),
            handshake_failures: history.handshake_failures(),
            checkpoint_height: history.checkpoint_height(),
            chain_count: history.chain_count(),
        })
    }

    /// The checkpoint verifier's height while it is at work, compared with the verified height
    /// in `history` when these facts were read ([`checkpoint_at_work`]); `height` is the newest.
    pub fn checkpoint_at_work(&self, history: &StatsHistory, height: u64) -> Option<u64> {
        checkpoint_at_work(self.checkpoint_height?, self.at, history, height)
    }
}

/// The signals every card reads, created once by the page.
#[derive(Clone, Copy)]
pub(crate) struct Dash {
    pub state: AppState,
    /// The range control's value: it scopes the tile deltas and sparklines and the charts,
    /// never the hero's pace, the current values, the problems or the peers.
    pub range: RwSignal<Range>,
    /// The node's and the computer's series of the stored history over the range's span, which
    /// the charts and sparklines draw.
    pub series: RwSignal<DashSeries>,
    /// The newest numbers: the published stats, or the last sample once zebrad stopped
    /// publishing, so the hero and tiles keep them.
    pub latest: Memo<Option<Sample>>,
    /// The health verdict, recomputed with every signal it reads.
    pub verdict: Memo<Verdict>,
    /// The facts from the newest metrics snapshot, kept while zebrad is stopped.
    pub metrics: Memo<Option<MetricsFacts>>,
    /// The details behind the statistics (the best block, the chain's supply and pools): the
    /// published ones, or the node's last ones once zebrad stopped publishing, so the Chain
    /// card keeps its last values, across switches of tabs too ([`shown_details`]). The peer
    /// table reads the node's peer list, `state.node().peers`.
    pub details: Memo<Option<NodeDetails>>,
}

impl Dash {
    /// zebrad is in [`Phase::Running`].
    pub fn running(self) -> bool {
        self.state
            .node()
            .status
            .with(|status| status.phase == Phase::Running)
    }

    /// The range's span, `None` for everything.
    pub fn span(self) -> Option<Duration> {
        self.range.get().span()
    }
}

/// The Dashboard's asks for peer lists, apart from the backend call so a native test can drive
/// them. Each node keeps where its asks stand ([`NodeState::peer_ask`]): an ask out and a
/// failure streak outlive the page, which is mounted only while it is shown.
#[derive(Clone, Copy)]
struct PeerAsks {
    /// The node to ask about now, tracked; `None` asks about none. The selected node, while the
    /// page is on screen in a shown window and the node runs and has answered (it has
    /// statistics): before its first answer the ask would fail as the monitor's calls do, an
    /// unwritten cookie among the reasons.
    wanted: Memo<Option<NodeState>>,
}

impl PeerAsks {
    fn new(tab: RwSignal<Tab>, shown: RwSignal<bool>, selected: RwSignal<NodeState>) -> Self {
        let wanted = Memo::new(move |_| {
            let node = selected.get();
            let asks = tab.get() == Tab::Dashboard
                && shown.get()
                && node.status.with(|status| status.phase == Phase::Running)
                && node.stats.with(Option::is_some);
            asks.then_some(node)
        });
        PeerAsks { wanted }
    }

    /// Asks for `node`'s peer list with `call` at `at`, unless an ask for that node is out,
    /// whichever visit of the page sent it, and records the list it brings as of `at`: when it
    /// was asked for, not when it landed. A failed ask keeps the node's last list; its error is
    /// the banner's text, for the first failure of the node's streak only, across visits too.
    async fn ask(
        self,
        node: NodeState,
        call: impl AsyncFnOnce(NodeId) -> api::ApiResult<Option<Vec<PeerInfo>>>,
        at: SystemTime,
    ) -> Option<String> {
        // A page that went before its ask ran (it is mounted only while shown) asks nothing.
        self.wanted.try_with_untracked(|_| ())?;
        // `None`: the node went (it was removed), and nothing is asked about it.
        let free = node
            .peer_ask
            .try_update_value(|ask| !std::mem::replace(&mut ask.out, true));
        if free != Some(true) {
            return None;
        }
        let result = call(node.id()).await;
        // The page may have gone meanwhile: the answer still lands, on the node, which outlives
        // it. A node removed meanwhile files nothing.
        let was_failing = node.peer_ask.try_update_value(|ask| {
            ask.out = false;
            std::mem::replace(&mut ask.failing, result.is_err())
        })?;
        match result {
            Ok(peers) => {
                node.record_peers(at, peers);
                None
            }
            Err(error) if !was_failing => {
                let name = node.info.with_untracked(|info| info.name.clone());
                Some(format!("Reading the peers of {name}: {error}"))
            }
            Err(_) => None,
        }
    }
}

/// While `wanted` holds a value: `first` with it at once, then `again` every `every`. A change
/// of the value, and the page going, clear the interval.
pub(crate) fn ask_while<T: Clone + PartialEq + Send + Sync + 'static>(
    wanted: Memo<Option<T>>,
    every: Duration,
    first: impl Fn(&T) + 'static,
    again: impl Fn(&T) + Clone + 'static,
) {
    Effect::new(move |_| {
        let Some(value) = wanted.get() else {
            return;
        };
        first(&value);
        let again = again.clone();
        if let Ok(handle) = set_interval_with_handle(move || again(&value), every) {
            on_cleanup(move || handle.clear());
        }
    });
}

/// Asks for the selected node's peer list at once, then every [`PEERS_INTERVAL`], while
/// [`PeerAsks::wanted`] names it.
fn ask_for_peers_while_shown(state: AppState) {
    let asks = PeerAsks::new(state.tab, state.shown, state.selected);
    let ask = move |node: &NodeState| {
        let node = *node;
        spawn_local(async move {
            let call = async |id: NodeId| api::get_node_peers(&id).await;
            if let Some(error) = asks.ask(node, call, clock::now()).await {
                state.backend_error.set(Some(error));
            }
        });
    };
    ask_while(asks.wanted, PEERS_INTERVAL, ask, ask);
}

/// The Dashboard's asks for its series of the stored history (`get_series`), apart from the
/// browser's timer and the backend call so a native test can drive them.
#[derive(Clone, Copy)]
struct SeriesAsks {
    /// The node and span to ask about now, with how many times the node's data was deleted
    /// ([`NodeState::chain_forgotten`]), tracked: none while the page is not on screen in a
    /// shown window.
    wanted: Memo<Option<(String, Span, u64)>>,
    /// What the answers brought.
    series: RwSignal<DashSeries>,
    /// An ask is out: one at a time, so answers land in the order they were asked for.
    out: StoredValue<bool>,
    /// [`SeriesAsks::follow`] ran while an ask was out: it asks again as soon as it lands.
    again: StoredValue<bool>,
    /// The last ask failed: only the first failure of a streak goes to the banner.
    failing: StoredValue<bool>,
}

impl SeriesAsks {
    fn new(
        tab: RwSignal<Tab>,
        shown: RwSignal<bool>,
        selected: RwSignal<NodeState>,
        range: RwSignal<Range>,
        series: RwSignal<DashSeries>,
    ) -> Self {
        let wanted = Memo::new(move |_| {
            let on_screen = tab.get() == Tab::Dashboard && shown.get();
            on_screen.then(|| {
                let node = selected.get();
                let id = node.info.with(|info| info.id.as_str().to_owned());
                (id, span_of(range.get()), node.chain_forgotten.get())
            })
        });
        SeriesAsks {
            wanted,
            series,
            out: StoredValue::new(false),
            again: StoredValue::new(false),
            failing: StoredValue::new(false),
        }
    }

    /// Starts the series over for the `wanted` node and span, when they are not theirs: another
    /// node's or span's points are not these, nor those of a chain Delete node data deleted
    /// since. The effect runs it, then asks, whenever the wanted node or span changes, when
    /// the node's data is deleted and when the page is shown again. An ask out then is for the
    /// old ones, or from before, and the effect's own ask is not made while it is out: the one
    /// out asks again as soon as it lands.
    fn follow(self, wanted: &(String, Span, u64)) {
        let (node, span, chain) = wanted;
        self.series
            .maybe_update(|series| series.follow(node, *span, *chain));
        if self.out.get_value() {
            self.again.set_value(true);
        }
    }

    /// Asks with `call` for what the series lack ([`DashSeries::asks`]), kind after kind, and
    /// takes the answers together, unless the series started over meanwhile, or an ask
    /// failed: the next ask asks for the same again. Nothing is asked while an ask is out, nor
    /// once the page went. Answers dropped, or [`SeriesAsks::follow`] run while they were out,
    /// ask again at once while the page is on screen: the node, span or refresh the effect
    /// wanted meanwhile would otherwise wait for the next interval. The text for the banner,
    /// for the first failure of a streak only.
    async fn ask(
        self,
        call: impl AsyncFn(SeriesKind, Vec<String>, Span, Option<u64>) -> api::ApiResult<SeriesReply>,
    ) -> Option<String> {
        if self.out.try_get_value() != Some(false) {
            return None;
        }
        self.out.set_value(true);
        let mut banner = None;
        // The series as the asks leave it: only `follow` and `apply` move its version, and
        // only this ask applies while it is out, so a version moved meanwhile is a series
        // started over, perhaps for the same node and span again, which the answers, from
        // where the old one reached, do not fit.
        while let Some((version, span, asks)) = self
            .series
            .try_with_untracked(|series| (series.version(), series.span(), series.asks()))
        {
            self.again.try_set_value(false);
            let mut answers = Vec::with_capacity(asks.len());
            let mut failure = None;
            for (kind, names, since) in asks {
                match call(kind, names, span, since).await {
                    Ok(reply) => answers.push((kind, reply)),
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            // The page may have gone meanwhile (it is mounted only while shown), and these
            // values with it: a failure still reaches the banner.
            let was_failing = self.failing.try_get_value().unwrap_or(false);
            self.failing.try_set_value(failure.is_some());
            let dropped = match failure {
                None => self
                    .series
                    .try_maybe_update(|series| {
                        let fits = series.version() == version;
                        (fits && series.apply(answers), !fits)
                    })
                    .unwrap_or(false),
                Some(error) => {
                    if !was_failing {
                        banner = Some(format!("Reading the stored history: {error}"));
                    }
                    false
                }
            };
            let again = dropped || self.again.try_get_value() == Some(true);
            let on_screen = self.wanted.try_get_untracked().flatten().is_some();
            if !(again && on_screen) {
                break;
            }
        }
        self.out.try_set_value(false);
        banner
    }
}

/// Asks for the shown node's series of the stored history and the computer's at once, then
/// every [`SERIES_INTERVAL`], while the page is on screen in a shown window ([`SeriesAsks`]);
/// another node or span, and a deletion of the node's data, start them over.
fn ask_for_series_while_shown(state: AppState, range: RwSignal<Range>) -> RwSignal<DashSeries> {
    let node = state.node().id();
    let series = RwSignal::new(DashSeries::new(
        node.as_str(),
        span_of(range.get_untracked()),
    ));
    let asks = SeriesAsks::new(state.tab, state.shown, state.selected, range, series);
    let ask = move || {
        spawn_local(async move {
            let call = async |kind, names: Vec<String>, span, since| {
                api::get_series(&names, kind, span, since).await
            };
            if let Some(error) = asks.ask(call).await {
                state.backend_error.set(Some(error));
            }
        });
    };
    let first = move |wanted: &(String, Span, u64)| {
        asks.follow(wanted);
        ask();
    };
    ask_while(asks.wanted, SERIES_INTERVAL, first, move |_| ask());
    series
}

/// The details the cards show for the `selected` node ([`Dash::details`]): the published ones,
/// or the node's last ones ([`NodeState::last_details`]), which the node keeps for the page,
/// mounted only while it is shown; another node's never stand in.
fn shown_details(selected: RwSignal<NodeState>) -> Memo<Option<NodeDetails>> {
    Memo::new(move |_| {
        let node = selected.get();
        node.details.get().or_else(|| node.last_details.get())
    })
}

/// Runs `f` with the verdict's input borrowed from the state. Inside a reactive context every
/// signal read is tracked; in an event handler none is.
pub(crate) fn with_health_input<R>(
    state: AppState,
    now: SystemTime,
    phase_since: SystemTime,
    f: impl FnOnce(&HealthInput<'_>) -> R,
) -> R {
    let node = state.node();
    with_resource_input(state, |resources| {
        node.status.with(|status| {
            node.stats.with(|stats| {
                node.rpc_error.with(|rpc_error| {
                    node.history.with(|history| {
                        node.metrics.with(|metrics| {
                            node.metrics_history.with(|metrics_history| {
                                node.insights.with(|insights| {
                                    state.update.with(|update| {
                                        f(&HealthInput {
                                            status,
                                            stats: stats.as_ref(),
                                            rpc_error: rpc_error.as_ref(),
                                            history,
                                            metrics: metrics.as_ref(),
                                            metrics_history,
                                            insights,
                                            update: update.as_ref(),
                                            resources,
                                            now,
                                            phase_since,
                                            woke_at: state.woke_at.get(),
                                        })
                                    })
                                })
                            })
                        })
                    })
                })
            })
        })
    })
}

/// Runs `f` with the selected node's resource facts and the computer's, borrowed from the
/// state, as [`with_health_input`] does. The app's [`AppState::memory_carrier`] says whether
/// the selected node carries the memory verdict.
fn with_resource_input<R>(state: AppState, f: impl FnOnce(ResourceInput<'_>) -> R) -> R {
    let node = state.node();
    node.info.with(|info| {
        let carries_memory = state
            .memory_carrier
            .with(|carrier| carrier.as_ref() == Some(&info.id));
        node.resources.with(|sample| {
            node.resource_history.with(|history| {
                state.machine.with(|machine| {
                    state.machine_history.with(|machine_history| {
                        f(ResourceInput {
                            info,
                            carries_memory,
                            node: sample.as_ref(),
                            history,
                            machine: machine.as_ref(),
                            machine_history,
                        })
                    })
                })
            })
        })
    })
}

/// The end-of-support warning of a node on `info`'s program: `End of support in 12 days.
/// zebrad 7.0.0 stops working at block 3,160,000 (about 3 Dec 2026). Update the launcher before
/// then.` ([`eos_advice`]).
pub(crate) fn eos_banner_text(
    info: &NodeInfo,
    version: &str,
    eos: &EosInfo,
    date: &str,
    now: SystemTime,
) -> String {
    let (program, advice, _) = eos_advice(info);
    format!(
        "End of support {}. {program} {version} stops working at block {} (about {date}). {advice}",
        relative(eos.estimated_time, now),
        thousands(eos.block_height)
    )
}

/// What moves the selected node past its end of support: a Zeal update for a bundled zebrad,
/// Node settings for any other program ([`eos_advice`]).
#[component]
fn EosFix() -> impl IntoView {
    let state = AppState::get();
    move || match state.node().info.with(|info| eos_advice(info).2) {
        Action::CheckForUpdates => view! { <CheckForUpdate /> }.into_any(),
        _ => view! {
            <button type="button" on:click=move |_| state.tab.set(Tab::NodeSettings)>
                "Open Node settings"
            </button>
        }
        .into_any(),
    }
}

/// The Blocks behind the tip chart's line.
const BEHIND: Line = Line {
    kind: SeriesKind::Behind,
    of: Of::Node,
    label: "Behind",
    class: "chart-series-1",
};

/// The Peers chart's line.
const PEERS: Line = Line {
    kind: SeriesKind::Peers,
    of: Of::Node,
    label: "Peers",
    class: "chart-series-1",
};

/// The Blocks behind the tip chart: zebrad's estimate of the tip minus the verified height,
/// from the stored history.
pub(crate) fn behind_chart(series: &DashSeries, range: Range) -> ChartData {
    series.chart(range, &[BEHIND])
}

/// The same chart's table: Behind, then the height and the estimated tip it comes from.
pub(crate) fn behind_table(series: &DashSeries, range: Range) -> ChartData {
    let height = Line {
        kind: SeriesKind::Height,
        label: "Height",
        class: "chart-series-muted",
        ..BEHIND
    };
    let mut data = series.chart(range, &[BEHIND, height]);
    if let [behind, height] = data.series.as_slice() {
        let tip = behind
            .values
            .iter()
            .zip(&height.values)
            .map(|(behind, height)| behind + height)
            .collect();
        data.series.push(Series {
            name: "Estimated tip".to_owned(),
            class: "chart-series-muted",
            values: tip,
        });
    }
    data
}

/// The Peers chart: the connected peers (`getinfo.connections`) from the stored history. Their
/// directions come only from the peer lists the Dashboard asks for while it shows the node,
/// so they are in the table, not drawn.
pub(crate) fn peers_chart(series: &DashSeries, range: Range) -> ChartData {
    series.chart(range, &[PEERS])
}

/// The Peers chart's table: the count, then by direction at the times a peer list reaches
/// ([`StatsHistory::peer_split_at`], a dash at the others), and the peer set's ready and
/// unready counts from the metrics page (the newest reading at or before each time, a dash
/// before the first), each while the histories have any.
pub(crate) fn peers_table(
    mut data: ChartData,
    history: &StatsHistory,
    metrics: &MetricsHistory,
) -> ChartData {
    let splits: Vec<Option<(u32, u32)>> = data
        .xs
        .iter()
        .map(|x| series::time_of(*x).and_then(|at| history.peer_split_at(at)))
        .collect();
    if splits.iter().any(Option::is_some) {
        let direction = |pick: fn((u32, u32)) -> u32| -> Vec<f64> {
            splits
                .iter()
                .map(|split| split.map_or(f64::NAN, |split| f64::from(pick(split))))
                .collect()
        };
        data.series.push(Series {
            name: "Outbound".to_owned(),
            class: "chart-series-muted",
            values: direction(|(_, outbound)| outbound),
        });
        data.series.push(Series {
            name: "Inbound".to_owned(),
            class: "chart-series-muted",
            values: direction(|(inbound, _)| inbound),
        });
    }
    for (name, metric) in [
        ("Ready", names::READY_PEERS),
        ("Unready", names::UNREADY_PEERS),
    ] {
        let values: Vec<f64> = data
            .xs
            .iter()
            .map(|x| series::time_of(*x).and_then(|at| metrics.value_at(metric, at)))
            .map(|value| value.unwrap_or(f64::NAN))
            .collect();
        if values.iter().any(|v| v.is_finite()) {
            data.series.push(Series {
                name: name.to_owned(),
                class: "chart-series-muted",
                values,
            });
        }
    }
    data
}

/// Every drawn point of the Behind line in the range (`behind`) is at the tip, and there are
/// two or more: the chart says so in words instead of drawing a flat zero. A point is at the
/// tip by the rule the hero and the verdict use ([`at_tip_behind`]), with the Height line's
/// value at its time (`height`); without one, within a block of the estimate. zebrad's
/// estimate runs ahead of a synced node while its newest block is a few minutes old, so a
/// node at the tip often reads 2 or 3 blocks behind.
pub(crate) fn all_at_tip(behind: &[series::Point], height: &[series::Point]) -> bool {
    let drawn = || behind.iter().filter_map(|&(x, behind)| Some((x, behind?)));
    drawn().nth(1).is_some()
        && drawn().all(|(x, behind)| {
            let height = series::value_at(height, x);
            if height.is_finite() {
                // Heights and block counts are whole numbers below 2^32, exact in an f64; a
                // height between two points is the line's there, whose fraction `as` drops,
                // and `as` saturates whatever else comes.
                at_tip_behind(height as u64, behind as u64)
            } else {
                behind <= 1.0
            }
        })
}

/// The Grafana line's sentence, naming the program of a node of `kind`.
pub(crate) fn grafana_line_text(has_url: bool, kind: NodeKind) -> String {
    if has_url {
        named(
            "Detailed charts of zebrad's metrics live in the Grafana tab.",
            kind,
        )
    } else {
        "Grafana is optional: the Grafana tab explains how to run it.".to_owned()
    }
}

#[component]
pub fn Dashboard() -> impl IntoView {
    let state = AppState::get();
    ask_for_peers_while_shown(state);

    // The running version and its end of support. The sentence is rebuilt only when they
    // change; the relative time in it follows the clock on its own.
    let eos = Memo::new(move |_| {
        state.node().stats.with(|stats| {
            let stats = stats.as_ref()?;
            Some((stats.zebrad_version.clone(), stats.eos.clone()?))
        })
    });
    // Only inside the backend's warning window; outside it the date is a Node details row.
    let eos_soon = Memo::new(move |_| {
        let now = state.now.get();
        eos.with(|eos| {
            eos.as_ref()
                .is_some_and(|(_, eos)| eos_within(eos.estimated_time, now, EOS_WARNING_WINDOW))
        })
    });
    let eos_text = move || {
        eos.get().map(|(version, eos)| {
            let date = local_date_short(eos.estimated_time);
            move || {
                let now = state.now.get();
                state
                    .node()
                    .info
                    .with(|info| eos_banner_text(info, &version, &eos, &date, now))
            }
        })
    };
    let halted = Memo::new(move |_| {
        state.node().status.with(|status| {
            status.phase
                == Phase::Failed {
                    class: ExitClass::EosHalt,
                }
        })
    });
    let banners = view! {
        <Show when=move || eos_soon.get()>
            <div class="banner banner-warn eos-banner" role="status">
                <span>{eos_text}</span>
                <div class="buttons">
                    <EosFix />
                </div>
            </div>
        </Show>
        <Show when=move || halted.get()>
            <div class="banner banner-error eos-banner" role="alert">
                <span>
                    <strong>
                        {move || {
                            let program = state.node().info.with(|info| eos_advice(info).0);
                            format!("This {program} release is past its end of support. ")
                        }}
                    </strong>
                    {move || {
                        state.node().info.with(|info| match info.program.channel() {
                            Some(_) => "It refuses to run, and restarting cannot help. A launcher update brings a newer zebrad.",
                            None => "It refuses to run, and restarting cannot help. Pick a newer release or file in Node settings.",
                        })
                    }}
                </span>
                <div class="buttons">
                    <EosFix />
                </div>
            </div>
        </Show>
    };

    let range = RwSignal::new(Range::default());
    let series = ask_for_series_while_shown(state, range);
    let latest = Memo::new(move |_| {
        state.node().stats.with(|stats| {
            state
                .node()
                .history
                .with(|history| history.sample_for(stats.as_ref()))
        })
    });
    let metrics = Memo::new(move |_| {
        state
            .node()
            .metrics_history
            .with(MetricsFacts::from_history)
    });
    // A stopped node keeps showing its last details; another node's never stand in.
    let details = shown_details(state.selected);
    // Until the first status the launcher is still connecting; the rules need a status.
    let verdict = Memo::new(move |_| {
        if !state.node().status_loaded.get() {
            return Verdict::connecting();
        }
        let now = state.now.get();
        let phase_since = state.node().phase_since.get();
        with_health_input(state, now, phase_since, health_verdict)
    });
    let dash = Dash {
        state,
        range,
        series,
        latest,
        verdict,
        metrics,
        details,
    };

    // Built again only with new points or another range, never on the clock.
    let behind = series::memo(series, range, behind_chart);
    let behind_rows = series::memo(series, range, behind_table);
    let peers = series::memo(series, range, peers_chart);
    // The directions and readiness of the times the chart has, as of its points.
    let peers_rows = series::memo(series, range, move |series, range| {
        let node = state.node();
        node.history.with(|history| {
            node.metrics_history
                .with(|metrics| peers_table(peers_chart(series, range), history, metrics))
        })
    });
    let empty = move |kind: SeriesKind| {
        Signal::derive(move || {
            let range = range.get();
            series.with(|series| series.empty_text(&[kind], false, range, "Collecting samples"))
        })
    };
    let at_tip_note = Signal::derive(move || {
        series
            .with(|series| {
                let range = range.get();
                all_at_tip(
                    series.window(SeriesKind::Behind, series.node(), range),
                    series.window(SeriesKind::Height, series.node(), range),
                )
            })
            .then(|| "At the tip for the whole range".to_owned())
    });

    let has_grafana_url = move || {
        state.settings.with(|settings| {
            settings
                .as_ref()
                .is_some_and(|settings| settings.grafana_url.is_some())
        })
    };

    view! {
        <div class="dashboard">
            {banners}
            <StatusCard dash />
            <RangeRow dash />
            <Tiles dash />
            <div class="chart-grid">
                <LineChart
                    title="Blocks behind the tip"
                    subtitle=Signal::derive(move || {
                        let kind = state.node().status.with(|status| status.kind);
                        named("zebrad's estimate of the tip minus the verified height, recorded every 10 s", kind)
                    })
                    data=behind
                    table_data=behind_rows
                    empty=empty(SeriesKind::Behind)
                    note=at_tip_note
                    from_zero=true
                    area=true
                />
                <LineChart
                    title="Peers"
                    subtitle="Connected peers, recorded every 10 s; the table adds them by direction while this page was shown"
                    data=peers
                    table_data=peers_rows
                    empty=empty(SeriesKind::Peers)
                    from_zero=true
                    area=true
                />
            </div>
            <ResourcesCard dash />
            <ActivityRow dash />
            <Details dash />
            // One node has no Overview: its alerts are here.
            {move || (!state.herd()).then(|| view! { <AlertList /> })}
            {Tab::Grafana.visible(backend::get()).then(|| view! {
                <p class="dash-grafana muted">
                    <span>
                        {move || {
                            let kind = state.node().status.with(|status| status.kind);
                            grafana_line_text(has_grafana_url(), kind)
                        }}
                    </span>
                    <button class="link" on:click=move |_| state.tab.set(Tab::Grafana)>
                        "Open the Grafana tab"
                    </button>
                </p>
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        future::{Future, poll_fn},
        pin::{Pin, pin},
        rc::Rc,
        task::{Context, Poll, Waker},
        time::UNIX_EPOCH,
    };

    use launcher_types::{
        MetricFamily, MetricKind, MetricSample, MetricsSnapshot, NodeKind, NodeProgram, NodeStats,
        Status,
    };

    use super::*;
    use crate::api::{ApiError, ApiResult};

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn family(name: &str, kind: MetricKind, value: f64) -> MetricFamily {
        MetricFamily {
            name: name.to_owned(),
            kind,
            help: None,
            samples: vec![MetricSample {
                name: name.to_owned(),
                labels: Vec::new(),
                value,
            }],
        }
    }

    #[test]
    fn metrics_facts_read_the_named_series() {
        assert_eq!(MetricsFacts::from_history(&MetricsHistory::default()), None);
        let snapshot = MetricsSnapshot {
            at: at(100),
            families: vec![
                family(names::DISK_BYTES, MetricKind::Gauge, 248_300_000_000.0),
                family(names::MEMPOOL_BYTES, MetricKind::Gauge, 44_400.4),
                family(names::READY_PEERS, MetricKind::Gauge, 11.0),
                family(names::UNREADY_PEERS, MetricKind::Gauge, 1.0),
                family(names::HANDSHAKE_FAILURES, MetricKind::Counter, 3.0),
                family(names::CHECKPOINT_HEIGHT, MetricKind::Gauge, 2_500_000.0),
                family(names::CHAIN_COUNT, MetricKind::Gauge, f64::NAN),
            ],
            peers: None,
            turned_away: None,
            handshake: None,
        };
        let mut history = MetricsHistory::default();
        history.push(&snapshot);
        let facts = MetricsFacts::from_history(&history).unwrap();
        assert_eq!(facts.at, at(100));
        assert_eq!(facts.disk_bytes, Some(248_300_000_000));
        assert_eq!(facts.memory_bytes, None, "not on this page");
        assert_eq!(facts.mempool_bytes, Some(44_400));
        assert_eq!(facts.ready_peers, Some(11));
        assert_eq!(facts.unready_peers, Some(1));
        assert_eq!(facts.obsolete_refused, None, "no counter in the page");
        assert_eq!(facts.handshake_failures, Some(3));
        assert_eq!(facts.checkpoint_height, Some(2_500_000));
        assert_eq!(facts.chain_count, None, "NaN reads as absent");
    }

    #[test]
    fn eos_banner_sentence() {
        let now = at(1_000_000);
        let eos = EosInfo {
            block_height: 3_160_000,
            estimated_time: now + Duration::from_secs(12 * 86_400 + 3600),
        };
        let bundled = crate::node_state::placeholder();
        assert_eq!(
            eos_banner_text(&bundled, "7.0.0", &eos, "3 Dec 2026", now),
            "End of support in 12 days. zebrad 7.0.0 stops working at block 3,160,000 (about 3 Dec 2026). Update the launcher before then."
        );
        // M4 review: a Zeal update does not move a release or a picked file on.
        let zakura = NodeInfo {
            kind: NodeKind::Zakura,
            program: NodeProgram::Release {
                tag: "v1.9.0".into(),
            },
            ..bundled
        };
        assert_eq!(
            eos_banner_text(&zakura, "1.9.0", &eos, "3 Dec 2026", now),
            "End of support in 12 days. zakurad 1.9.0 stops working at block 3,160,000 (about 3 Dec 2026). Pick a newer release or file in Node settings before then."
        );
    }

    /// A node's series of `kind` from `points` over the last hour, as `get_series` gives them
    /// with the newest rows at `at`.
    fn answer(at: u64, points: &[crate::series::Point]) -> SeriesReply {
        SeriesReply {
            at,
            since: None,
            series: vec![launcher_types::history::Series {
                node: "zebrad-mainnet".into(),
                name: "Mainnet".into(),
                x_is_height: false,
                points: points.to_vec(),
            }],
        }
    }

    /// The node's series of Behind and Height over the last hour, at 1000 and 1010 s.
    fn heights() -> DashSeries {
        let mut series = DashSeries::new("zebrad-mainnet", Span::H1);
        series.apply([
            (
                SeriesKind::Behind,
                answer(
                    1010,
                    &[(1000.0, Some(170_000.0)), (1010.0, Some(169_900.0))],
                ),
            ),
            (
                SeriesKind::Height,
                answer(
                    1010,
                    &[(1000.0, Some(2_950_000.0)), (1010.0, Some(2_950_100.0))],
                ),
            ),
        ]);
        series
    }

    #[test]
    fn behind_chart_is_the_remaining_blocks() {
        let series = heights();
        let data = behind_chart(&series, Range::Hour1);
        assert_eq!(data.xs, vec![1000.0, 1010.0]);
        assert_eq!(data.series.len(), 1);
        assert_eq!(data.series[0].name, "Behind");
        assert_eq!(data.series[0].values, vec![170_000.0, 169_900.0]);
        let table = behind_table(&series, Range::Hour1);
        let names: Vec<_> = table.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Behind", "Height", "Estimated tip"]);
        assert_eq!(table.series[1].values, vec![2_950_000.0, 2_950_100.0]);
        assert_eq!(table.series[2].values, vec![3_120_000.0, 3_120_000.0]);
        let none = DashSeries::new("zebrad-mainnet", Span::H1);
        assert_eq!(behind_chart(&none, Range::Hour1).len(), 0);
        assert_eq!(behind_table(&none, Range::Hour1).series.len(), 0);
    }

    /// The Peers chart draws the stored count; its table adds the directions where a peer list
    /// the Dashboard asked for reaches the time, a dash elsewhere, and the readiness from the
    /// metrics.
    #[test]
    fn the_peers_table_adds_the_directions_of_the_lists_that_reach_its_times() {
        let mut series = DashSeries::new("zebrad-mainnet", Span::H1);
        series.apply([(
            SeriesKind::Peers,
            answer(1010, &[(1000.0, Some(8.0)), (1010.0, Some(9.0))]),
        )]);
        let chart = peers_chart(&series, Range::Hour1);
        let names: Vec<_> = chart
            .series
            .iter()
            .map(|s| (s.name.as_str(), s.class))
            .collect();
        assert_eq!(names, vec![("Peers", "chart-series-1")]);
        assert_eq!(chart.series[0].values, vec![8.0, 9.0]);
        let plain = peers_table(
            chart.clone(),
            &StatsHistory::default(),
            &MetricsHistory::default(),
        );
        assert_eq!(plain, chart, "no list and no metrics: the count alone");
        let mut history = StatsHistory::default();
        history.record_peers(at(1005), &peer_list(3, 6));
        let mut metrics = MetricsHistory::default();
        metrics.push(&MetricsSnapshot {
            at: at(1003),
            families: vec![
                family(names::READY_PEERS, MetricKind::Gauge, 7.0),
                family(names::UNREADY_PEERS, MetricKind::Gauge, 1.0),
            ],
            peers: None,
            turned_away: None,
            handshake: None,
        });
        let table = peers_table(chart, &history, &metrics);
        let names: Vec<_> = table.series.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Peers", "Outbound", "Inbound", "Ready", "Unready"]
        );
        assert_eq!(table.series[0].values, vec![8.0, 9.0]);
        // The list was asked for at 1005 s: it reaches the time 1010, not 1000.
        assert!(table.series[1].values[0].is_nan());
        assert_eq!(table.series[1].values[1], 6.0);
        assert_eq!(table.series[2].values[1], 3.0);
        assert!(table.series[3].values[0].is_nan());
        assert_eq!(table.series[3].values[1], 7.0);
        assert_eq!(table.series[4].values[1], 1.0);
    }

    /// What `get_node_peers` answers.
    type PeersAnswer = ApiResult<Option<Vec<PeerInfo>>>;

    /// A fake `get_node_peers` for [`PeerAsks::ask`]: each call notes the node it asks about
    /// and waits until the test answers it, by its index.
    #[derive(Clone, Default)]
    struct FakeApi {
        calls: Rc<RefCell<Vec<NodeId>>>,
        answers: Rc<RefCell<HashMap<usize, PeersAnswer>>>,
    }

    impl FakeApi {
        fn call(&self) -> impl AsyncFnOnce(NodeId) -> PeersAnswer {
            let api = self.clone();
            async move |id: NodeId| {
                let index = {
                    let mut calls = api.calls.borrow_mut();
                    calls.push(id);
                    calls.len() - 1
                };
                poll_fn(|_| match api.answers.borrow_mut().remove(&index) {
                    Some(answer) => Poll::Ready(answer),
                    None => Poll::Pending,
                })
                .await
            }
        }

        fn answer(&self, index: usize, answer: PeersAnswer) {
            self.answers.borrow_mut().insert(index, answer);
        }

        /// Answers the next call before it is made.
        fn answer_next(&self, answer: PeersAnswer) {
            let index = self.calls.borrow().len();
            self.answer(index, answer);
        }

        fn count(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    fn poll<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    fn node_named(id: &str, name: &str) -> NodeState {
        NodeState::new_at(
            NodeInfo {
                id: NodeId::new(id).expect("the tests name their nodes with lowercase slugs"),
                name: name.to_owned(),
                ..crate::node_state::placeholder()
            },
            at(0),
        )
    }

    /// A node that runs and has answered in this run.
    fn running_node(id: &str, name: &str) -> NodeState {
        let node = node_named(id, name);
        node.record_status_at(
            Status {
                phase: Phase::Running,
                ..Status::default()
            },
            at(0),
        );
        node.record_stats(Some(node_stats(1)));
        node
    }

    fn node_stats(secs: u64) -> NodeStats {
        NodeStats {
            best: None,
            height: 3_120_000,
            estimated_height: 3_120_000,
            verification_progress: 1.0,
            peers: 2,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: at(secs),
        }
    }

    fn peer_list(inbound: usize, outbound: usize) -> Vec<PeerInfo> {
        (0..inbound + outbound)
            .map(|index| PeerInfo {
                addr: format!("192.0.2.{index}:8233"),
                inbound: index < inbound,
                user_agent: None,
                protocol_version: None,
                state: None,
                last_seen: None,
                ping_secs: None,
            })
            .collect()
    }

    /// The asks' Memo follows the tab, the window and the selected node's phase and answers:
    /// a change of any of them asks about another node or none.
    #[test]
    fn peers_are_wanted_only_for_a_shown_running_node() {
        let owner = Owner::new();
        owner.with(|| {
            let node = running_node("zebrad-mainnet", "Mainnet");
            let (tab, shown, selected) = (
                RwSignal::new(Tab::Dashboard),
                RwSignal::new(true),
                RwSignal::new(node),
            );
            let asks = PeerAsks::new(tab, shown, selected);
            assert_eq!(asks.wanted.get_untracked(), Some(node));
            shown.set(false);
            assert_eq!(asks.wanted.get_untracked(), None, "hidden");
            shown.set(true);
            tab.set(Tab::Logs);
            assert_eq!(asks.wanted.get_untracked(), None, "another tab");
            tab.set(Tab::Dashboard);
            assert_eq!(asks.wanted.get_untracked(), Some(node));
            // Another node, that has not answered yet: none until it does.
            let other = node_named("zebrad-testnet", "Testnet");
            other.record_status_at(
                Status {
                    phase: Phase::Running,
                    ..Status::default()
                },
                at(0),
            );
            selected.set(other);
            assert_eq!(asks.wanted.get_untracked(), None, "no answer yet");
            other.record_stats(Some(node_stats(2)));
            assert_eq!(asks.wanted.get_untracked(), Some(other));
            other.record_status_at(Status::default(), at(3));
            assert_eq!(asks.wanted.get_untracked(), None, "stopped");
        });
        // crates/launcher-core/tests/footprint.rs models the same 60 s.
        assert_eq!(PEERS_INTERVAL, Duration::from_secs(60));
    }

    /// One ask at a time; the list an ask brings is the node's; a failed ask keeps it, and only
    /// the first failure of a streak reaches the banner.
    #[test]
    fn one_ask_at_a_time_and_one_banner_per_failure_streak() {
        let owner = Owner::new();
        owner.with(|| {
            let node = running_node("zebrad-mainnet", "Mainnet");
            let asks = PeerAsks::new(
                RwSignal::new(Tab::Dashboard),
                RwSignal::new(true),
                RwSignal::new(node),
            );
            let api = FakeApi::default();
            let mut first = pin!(asks.ask(node, api.call(), at(5)));
            assert!(poll(first.as_mut()).is_pending());
            assert_eq!(api.count(), 1);
            let mut again = pin!(asks.ask(node, api.call(), at(6)));
            assert_eq!(poll(again.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), 1, "its ask is out");
            api.answer(0, Ok(Some(peer_list(1, 2))));
            assert_eq!(poll(first.as_mut()), Poll::Ready(None));
            assert_eq!(node.peers.get_untracked(), Some(peer_list(1, 2)));

            let ask = |answer| {
                api.answer_next(answer);
                let mut ask = pin!(asks.ask(node, api.call(), at(20)));
                match poll(ask.as_mut()) {
                    Poll::Ready(banner) => banner,
                    Poll::Pending => panic!("answered before it was made"),
                }
            };
            let refused = || Err(ApiError("connection refused".into()));
            assert_eq!(
                ask(refused()).as_deref(),
                Some("Reading the peers of Mainnet: connection refused")
            );
            assert_eq!(ask(refused()), None, "the same streak");
            assert_eq!(node.peers.get_untracked(), Some(peer_list(1, 2)), "kept");
            assert_eq!(ask(Ok(Some(peer_list(0, 3)))), None);
            assert_eq!(node.peers.get_untracked(), Some(peer_list(0, 3)));
            assert!(ask(refused()).is_some(), "a new streak");
            // The node stopped meanwhile: no list.
            assert_eq!(ask(Ok(None)), None);
            assert_eq!(node.peers.get_untracked(), None);
        });
    }

    /// Review of 592be95: one ask in flight for the whole page let a node selected again while
    /// its ask was out get a second one, and the slower, older answer landed last and became
    /// its newest list, filed at its landing time. Now each node has one ask at a time, and a
    /// list is filed at the time it was asked for.
    #[test]
    fn each_node_has_one_ask_at_a_time_and_its_list_is_filed_when_asked() {
        let owner = Owner::new();
        owner.with(|| {
            let (a, b) = (
                running_node("zebrad-mainnet", "Mainnet"),
                running_node("zebrad-testnet", "Testnet"),
            );
            let asks = PeerAsks::new(
                RwSignal::new(Tab::Dashboard),
                RwSignal::new(true),
                RwSignal::new(a),
            );
            let api = FakeApi::default();
            // A, then B, then A again while A's first ask is out.
            let mut a_slow = pin!(asks.ask(a, api.call(), at(10)));
            assert!(poll(a_slow.as_mut()).is_pending());
            let mut b_ask = pin!(asks.ask(b, api.call(), at(11)));
            assert!(poll(b_ask.as_mut()).is_pending(), "B has its own ask");
            let mut a_again = pin!(asks.ask(a, api.call(), at(12)));
            assert_eq!(poll(a_again.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), 2, "A's ask is still out");
            // B's answer frees B only.
            api.answer(1, Ok(Some(peer_list(0, 1))));
            assert_eq!(poll(b_ask.as_mut()), Poll::Ready(None));
            let mut a_still = pin!(asks.ask(a, api.call(), at(13)));
            assert_eq!(poll(a_still.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), 2);
            // A sample filed while A's ask was out reads the list's counts once it lands: the
            // list is as of the ask, 10 s, not the landing.
            a.record_stats(Some(node_stats(20)));
            api.answer(0, Ok(Some(peer_list(2, 6))));
            assert_eq!(poll(a_slow.as_mut()), Poll::Ready(None));
            assert_eq!(
                a.history
                    .with_untracked(|history| history.peer_split_at(at(20))),
                Some((2, 6))
            );
            // Free again: A's next ask goes out.
            let mut a_next = pin!(asks.ask(a, api.call(), at(25)));
            assert!(poll(a_next.as_mut()).is_pending());
            assert_eq!(api.count(), 3);
            api.answer(2, Ok(Some(peer_list(2, 6))));
            assert_eq!(poll(a_next.as_mut()), Poll::Ready(None));

            // Each node's failures are a streak of their own.
            let ask = |node, answer| {
                api.answer_next(answer);
                let mut ask = pin!(asks.ask(node, api.call(), at(40)));
                match poll(ask.as_mut()) {
                    Poll::Ready(banner) => banner,
                    Poll::Pending => panic!("answered before it was made"),
                }
            };
            let refused = || Err(ApiError("connection refused".into()));
            assert!(ask(b, refused()).is_some());
            assert_eq!(
                ask(a, refused()).as_deref(),
                Some("Reading the peers of Mainnet: connection refused")
            );
            assert_eq!(ask(b, refused()), None);
            assert_eq!(ask(a, refused()), None);
        });
    }

    /// The Dashboard is mounted only while it is shown (M3 §2.7), so it can go while an ask is
    /// out. The answer still lands: the list and where the asks stand are the node's, which
    /// outlives the page, and a failure still reaches the banner. An ask that first runs after
    /// the page went asks nothing. Each of these read a disposed value and panicked before.
    #[test]
    fn an_ask_out_when_the_page_goes_still_lands() {
        let app = Owner::new();
        app.with(|| {
            let (node, other) = (
                running_node("zebrad-mainnet", "Mainnet"),
                running_node("zebrad-testnet", "Testnet"),
            );
            let api = FakeApi::default();
            let page = app.child();
            let (mut listed, mut refused, mut late) = page.with(|| {
                let asks = PeerAsks::new(
                    RwSignal::new(Tab::Dashboard),
                    RwSignal::new(true),
                    RwSignal::new(node),
                );
                (
                    Box::pin(asks.ask(node, api.call(), at(5))),
                    Box::pin(asks.ask(other, api.call(), at(5))),
                    // Spawned, but first run after the page went.
                    Box::pin(asks.ask(node, api.call(), at(6))),
                )
            });
            assert!(poll(listed.as_mut()).is_pending());
            assert!(poll(refused.as_mut()).is_pending());
            assert_eq!(api.count(), 2);
            page.cleanup();
            assert_eq!(poll(late.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), 2, "nothing is asked for a page that went");
            api.answer(0, Ok(Some(peer_list(1, 2))));
            assert_eq!(poll(listed.as_mut()), Poll::Ready(None));
            assert_eq!(node.peers.get_untracked(), Some(peer_list(1, 2)));
            api.answer(1, Err(ApiError("connection refused".into())));
            assert_eq!(
                poll(refused.as_mut()),
                Poll::Ready(Some(
                    "Reading the peers of Testnet: connection refused".to_owned()
                ))
            );
        });
    }

    /// Review of S33 (43d1c4d): each visit of the Dashboard made its asks' bookkeeping afresh.
    /// A visit while a node's ask was out sent it a second one, so an older, slower answer
    /// could land last and replace the newer list (the bug the review of 592be95 fixed), and
    /// each visit showed a failure streak's banner again, however often the user dismissed it.
    /// The node keeps that bookkeeping now, so it spans visits.
    #[test]
    fn a_nodes_ask_and_failure_streak_span_visits_of_the_page() {
        let app = Owner::new();
        app.with(|| {
            let node = running_node("zebrad-mainnet", "Mainnet");
            let api = FakeApi::default();
            let visit = || {
                let page = app.child();
                let asks = page.with(|| {
                    PeerAsks::new(
                        RwSignal::new(Tab::Dashboard),
                        RwSignal::new(true),
                        RwSignal::new(node),
                    )
                });
                (page, asks)
            };
            let timed_out = || Err(ApiError("timed out".into()));
            // An ask goes out, and the user leaves the page before it lands.
            let (page, asks) = visit();
            let mut first = Box::pin(asks.ask(node, api.call(), at(5)));
            assert!(poll(first.as_mut()).is_pending());
            page.cleanup();
            // Back on the Dashboard while it is out: no second ask for the node.
            let (page, asks) = visit();
            let mut again = Box::pin(asks.ask(node, api.call(), at(20)));
            assert_eq!(poll(again.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), 1, "the first ask is still out");
            // It fails: the first failure of the streak reaches the banner.
            api.answer(0, timed_out());
            assert_eq!(
                poll(first.as_mut()),
                Poll::Ready(Some("Reading the peers of Mainnet: timed out".to_owned()))
            );
            page.cleanup();
            // The user dismissed it, left and came back: the same streak, no banner.
            let (page, asks) = visit();
            api.answer_next(timed_out());
            let mut next = Box::pin(asks.ask(node, api.call(), at(35)));
            assert_eq!(poll(next.as_mut()), Poll::Ready(None), "the same streak");
            assert_eq!(api.count(), 2);
            page.cleanup();
            // An answer ends the streak; the next failure is a new one, on any visit.
            let (page, asks) = visit();
            api.answer_next(Ok(Some(peer_list(1, 2))));
            let mut listed = Box::pin(asks.ask(node, api.call(), at(50)));
            assert_eq!(poll(listed.as_mut()), Poll::Ready(None));
            assert_eq!(node.peers.get_untracked(), Some(peer_list(1, 2)));
            page.cleanup();
            let (_page, asks) = visit();
            api.answer_next(timed_out());
            let mut failed = Box::pin(asks.ask(node, api.call(), at(65)));
            assert!(
                matches!(poll(failed.as_mut()), Poll::Ready(Some(_))),
                "a new streak"
            );
        });
    }

    /// The details of a poll at `secs`, with the rows only they give the Chain card.
    fn chain_details(secs: u64) -> NodeDetails {
        NodeDetails {
            best_block_hash: Some("00000000019a7c4b".into()),
            headers: Some(3_120_010),
            difficulty: Some(84_012_345.5),
            size_on_disk: Some(260_000_000_000),
            chain_supply_zec: Some(15_400_000.0),
            value_pools: Vec::new(),
            active_upgrade: Some("NU6.1".into()),
            subversion: Some("/Zebra:7.3.0/".into()),
            protocol_version: Some(170_140),
            mempool_bytes: Some(44_400),
            mempool_usage: None,
            updated_at: at(secs),
        }
    }

    /// Review of S33 (43d1c4d): the Dashboard is mounted only while it is shown, and it kept a
    /// stopped node's last details in a memo of its own, which each visit started empty, so
    /// the Chain card lost its Headers, Best block, Difficulty, Size on disk, mempool bytes,
    /// Chain supply and Value pools on a switch of tabs. The node keeps them now: a visit after
    /// the node stopped shows them, whether it stopped while the page was on screen or not, and
    /// another node's never stand in.
    #[test]
    fn a_stopped_nodes_last_details_outlive_the_page() {
        let app = Owner::new();
        app.with(|| {
            let (node, other) = (
                running_node("zebrad-mainnet", "Mainnet"),
                running_node("zebrad-testnet", "Testnet"),
            );
            node.record_details(Some(chain_details(10)));
            let selected = RwSignal::new(node);
            let visit = || {
                let page = app.child();
                let details = page.with(|| shown_details(selected));
                (page, details)
            };
            let (page, details) = visit();
            assert_eq!(details.get_untracked(), Some(chain_details(10)));
            // The node stops while the page is on screen.
            node.record_details(None);
            assert_eq!(details.get_untracked(), Some(chain_details(10)));
            page.cleanup();
            // The Logs tab, then the Dashboard again: a new page.
            let (page, details) = visit();
            assert_eq!(
                details.get_untracked(),
                Some(chain_details(10)),
                "kept across a switch of tabs"
            );
            selected.set(other);
            assert_eq!(details.get_untracked(), None, "not another node's");
            selected.set(node);
            assert_eq!(details.get_untracked(), Some(chain_details(10)));
            page.cleanup();
            // The other node stops while another tab is on screen.
            other.record_details(Some(chain_details(20)));
            other.record_details(None);
            selected.set(other);
            let (_page, details) = visit();
            assert_eq!(details.get_untracked(), Some(chain_details(20)));
        });
    }

    /// Sweep 4's V4: Delete node data left the node's statistics and metrics histories and its
    /// last details in place, so the Dashboard went on showing the deleted chain until the
    /// next run answered: the hero "100 %" / "At the chain tip · height 3,120,000", the Disk
    /// tile's 312.4 GB and the Chain card's "Size on disk".
    #[test]
    fn deleted_node_data_leaves_the_dashboard_no_chain_to_show() {
        let app = Owner::new();
        app.with(|| {
            let node = running_node("zebrad-mainnet", "Mainnet");
            node.record_details(Some(chain_details(1)));
            node.record_metrics(Some(MetricsSnapshot {
                at: at(1),
                families: vec![family(
                    names::DISK_BYTES,
                    MetricKind::Gauge,
                    312_400_000_000.0,
                )],
                peers: None,
                turned_away: None,
                handshake: None,
            }));
            // The node stops: the page keeps its last values, muted.
            node.record_stats(None);
            node.record_details(None);
            node.record_metrics(None);
            node.record_status_at(Status::default(), at(2));
            let selected = RwSignal::new(node);
            let details = shown_details(selected);
            let latest = || {
                node.history
                    .with_untracked(|history| history.sample_for(None))
            };
            let disk = || {
                node.metrics_history
                    .with_untracked(MetricsFacts::from_history)
                    .and_then(|facts| facts.disk_bytes)
            };
            assert_eq!(latest().map(|sample| sample.height), Some(3_120_000));
            assert_eq!(disk(), Some(312_400_000_000));
            assert!(details.get_untracked().is_some());
            // Settings > Delete node data succeeds.
            node.forget_chain();
            assert_eq!(latest(), None, "the hero and tiles have no height");
            assert_eq!(disk(), None, "the Disk tile has no state size");
            assert_eq!(
                details.get_untracked(),
                None,
                "the Chain card has no size on disk"
            );
        });
    }

    /// What a call to `get_series` asked for: the kind, the names and the `since`.
    type Asked = (SeriesKind, Vec<String>, Option<u64>);

    /// A fake `get_series` for [`SeriesAsks::ask`]: each call notes what it asks for, waits
    /// while the test holds the answers, and answers as the backend does, or fails. The first
    /// named node has a row every 10 s from 1000 s to [`FakeSeries::at`]; an answer to a
    /// `since` has only the rows after it.
    #[derive(Clone)]
    struct FakeSeries {
        calls: Rc<RefCell<Vec<Asked>>>,
        held: Rc<Cell<bool>>,
        failing: Rc<Cell<bool>>,
        /// The backend forgot the node's series (Delete node data): its answers have no points.
        forgotten: Rc<Cell<bool>>,
        /// When the newest row was taken.
        at: Rc<Cell<u64>>,
    }

    impl Default for FakeSeries {
        fn default() -> Self {
            FakeSeries {
                calls: Rc::default(),
                held: Rc::default(),
                failing: Rc::default(),
                forgotten: Rc::default(),
                at: Rc::new(Cell::new(1010)),
            }
        }
    }

    impl FakeSeries {
        fn call(
            &self,
        ) -> impl AsyncFn(SeriesKind, Vec<String>, Span, Option<u64>) -> ApiResult<SeriesReply>
        {
            let fake = self.clone();
            async move |kind: SeriesKind, names: Vec<String>, _span: Span, since: Option<u64>| {
                let node = names[0].clone();
                fake.calls.borrow_mut().push((kind, names, since));
                poll_fn(|_| {
                    if fake.held.get() {
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
                if fake.failing.get() {
                    return Err(ApiError("timed out".into()));
                }
                let at = fake.at.get();
                let since = SeriesReply::follows(since, at);
                let points = (1000..=at)
                    .step_by(10)
                    .filter(|t| since.is_none_or(|since| *t > since))
                    .filter(|_| !fake.forgotten.get())
                    // The fake's times are far below 2^53, exact in an f64.
                    .map(|t| (t as f64, Some((t - 1000) as f64 / 10.0 + 1.0)))
                    .collect();
                Ok(SeriesReply {
                    at,
                    since,
                    series: vec![launcher_types::history::Series {
                        name: node.clone(),
                        node,
                        x_is_height: false,
                        points,
                    }],
                })
            }
        }

        /// The `since`s of the calls from the `from`th on.
        fn sinces(&self, from: usize) -> Vec<Option<u64>> {
            self.calls.borrow()[from..]
                .iter()
                .map(|(_, _, since)| *since)
                .collect()
        }

        /// The first name of each call from the `from`th on.
        fn nodes(&self, from: usize) -> Vec<String> {
            self.calls.borrow()[from..]
                .iter()
                .map(|(_, names, _)| names[0].clone())
                .collect()
        }

        /// The times of the node's drawn Height points in `series`.
        fn heights_at(series: RwSignal<DashSeries>) -> Vec<f64> {
            series.with_untracked(|series| {
                series
                    .window(SeriesKind::Height, series.node(), Range::All)
                    .iter()
                    .filter(|(_, y)| y.is_some())
                    .map(|(x, _)| *x)
                    .collect()
            })
        }

        fn count(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    /// The asks follow the tab, the window, the node and the range's span; one at a time asks
    /// for each kind, with the computer's CPU and memory, from where the last answers reached,
    /// and takes the answers together; answers for a node no longer shown are dropped; only
    /// the first failure of a streak reaches the banner; an ask out when the page goes still
    /// lands.
    #[test]
    fn series_asks_take_their_answers_together_and_only_for_their_node() {
        let app = Owner::new();
        app.with(|| {
            let node = running_node("zebrad-mainnet", "Mainnet");
            let (tab, shown, range) = (
                RwSignal::new(Tab::Dashboard),
                RwSignal::new(true),
                RwSignal::new(Range::Hour1),
            );
            let series = RwSignal::new(DashSeries::new("zebrad-mainnet", Span::H1));
            let page = app.child();
            let asks =
                page.with(|| SeriesAsks::new(tab, shown, RwSignal::new(node), range, series));
            let wanted = |span| Some(("zebrad-mainnet".to_owned(), span, 0));
            assert_eq!(asks.wanted.get_untracked(), wanted(Span::H1));
            range.set(Range::Min15);
            assert_eq!(
                asks.wanted.get_untracked(),
                wanted(Span::H1),
                "the same span"
            );
            range.set(Range::All);
            assert_eq!(asks.wanted.get_untracked(), wanted(Span::All));
            range.set(Range::Hour1);
            shown.set(false);
            assert_eq!(asks.wanted.get_untracked(), None, "hidden");
            shown.set(true);
            tab.set(Tab::Logs);
            assert_eq!(asks.wanted.get_untracked(), None, "another tab");
            tab.set(Tab::Dashboard);

            let api = FakeSeries::default();
            let ask = || {
                let mut ask = pin!(asks.ask(api.call()));
                match poll(ask.as_mut()) {
                    Poll::Ready(banner) => banner,
                    Poll::Pending => panic!("answered at once"),
                }
            };
            assert_eq!(ask(), None);
            let calls = api.calls.borrow().clone();
            let kinds: Vec<_> = calls.iter().map(|(kind, _, _)| *kind).collect();
            assert_eq!(kinds, crate::series::KINDS);
            assert_eq!(
                calls[0].1,
                ["zebrad-mainnet".to_owned(), "machine".to_owned()]
            );
            assert_eq!(calls[4].1, ["zebrad-mainnet".to_owned()], "the height");
            assert!(calls.iter().all(|(_, _, since)| since.is_none()));
            assert_eq!(series.with_untracked(DashSeries::version), 1, "one change");
            assert_eq!(ask(), None);
            assert!(
                api.calls.borrow()[7..]
                    .iter()
                    .all(|(_, _, since)| *since == Some(1010)),
                "from where the answers reached"
            );
            assert_eq!(series.with_untracked(DashSeries::version), 1, "nothing new");

            // One at a time: an ask made while one is out, as the interval's, asks nothing,
            // then or when the one out lands.
            api.held.set(true);
            let mut out = pin!(asks.ask(api.call()));
            assert!(poll(out.as_mut()).is_pending());
            let count = api.count();
            let mut again = pin!(asks.ask(api.call()));
            assert_eq!(poll(again.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), count, "its ask is out");
            api.held.set(false);
            assert_eq!(poll(out.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), count + 6, "the ask out, alone");

            // Another node picked while an ask is out: the answers for the node no longer
            // shown are dropped, and the new node is asked about, for its whole span, as soon
            // as they land, not an interval later.
            api.held.set(true);
            let from = api.count();
            let mut out = pin!(asks.ask(api.call()));
            assert!(poll(out.as_mut()).is_pending());
            asks.follow(&("zebrad-testnet".to_owned(), Span::H1, 0));
            assert_eq!(series.with_untracked(DashSeries::version), 2);
            api.held.set(false);
            assert_eq!(poll(out.as_mut()), Poll::Ready(None));
            assert_eq!(api.sinces(from), [[Some(1010); 7], [None; 7]].concat());
            assert_eq!(api.nodes(from)[7..], ["zebrad-testnet"; 7]);
            assert_eq!(
                series.with_untracked(|series| series.node().to_owned()),
                "zebrad-testnet"
            );
            assert_eq!(FakeSeries::heights_at(series), [1000.0, 1010.0]);

            // A node left and picked again while a refresh is out (A, B, A): the series
            // started over, and the refresh's answers, which follow the points it had before,
            // are dropped (they would leave only the rows after its `since`) and the whole
            // span is asked for again.
            asks.follow(&("zebrad-mainnet".to_owned(), Span::H1, 0));
            assert_eq!(ask(), None);
            assert_eq!(FakeSeries::heights_at(series), [1000.0, 1010.0]);
            api.held.set(true);
            api.at.set(1020);
            let from = api.count();
            let mut out = pin!(asks.ask(api.call()));
            assert!(poll(out.as_mut()).is_pending());
            asks.follow(&("zebrad-testnet".to_owned(), Span::H1, 0));
            asks.follow(&("zebrad-mainnet".to_owned(), Span::H1, 0));
            api.held.set(false);
            assert_eq!(poll(out.as_mut()), Poll::Ready(None));
            assert_eq!(api.sinces(from), [[Some(1010); 7], [None; 7]].concat());
            assert_eq!(
                FakeSeries::heights_at(series),
                [1000.0, 1010.0, 1020.0],
                "the whole span, not only the refresh's row"
            );
            // The same with a span: 1 h, 4 h, 1 h.
            api.held.set(true);
            api.at.set(1030);
            let from = api.count();
            let mut out = pin!(asks.ask(api.call()));
            assert!(poll(out.as_mut()).is_pending());
            asks.follow(&("zebrad-mainnet".to_owned(), Span::H6, 0));
            asks.follow(&("zebrad-mainnet".to_owned(), Span::H1, 0));
            api.held.set(false);
            assert_eq!(poll(out.as_mut()), Poll::Ready(None));
            assert_eq!(api.sinces(from), [[Some(1020); 7], [None; 7]].concat());
            assert_eq!(
                FakeSeries::heights_at(series),
                [1000.0, 1010.0, 1020.0, 1030.0]
            );

            // The page shown again while an ask is out: it lands, and a refresh follows at
            // once, from where it reached.
            api.held.set(true);
            api.at.set(1040);
            let from = api.count();
            let mut out = pin!(asks.ask(api.call()));
            assert!(poll(out.as_mut()).is_pending());
            asks.follow(&("zebrad-mainnet".to_owned(), Span::H1, 0));
            api.held.set(false);
            assert_eq!(poll(out.as_mut()), Poll::Ready(None));
            assert_eq!(
                api.sinces(from),
                [[Some(1030); 7], [Some(1040); 7]].concat()
            );
            assert_eq!(FakeSeries::heights_at(series).last(), Some(&1040.0));

            // A node picked, then the page hidden, while an ask is out: nothing is asked
            // while it is hidden; shown again, the page asks for the whole span.
            api.held.set(true);
            let from = api.count();
            let mut out = pin!(asks.ask(api.call()));
            assert!(poll(out.as_mut()).is_pending());
            asks.follow(&("zebrad-testnet".to_owned(), Span::H1, 0));
            shown.set(false);
            api.held.set(false);
            assert_eq!(poll(out.as_mut()), Poll::Ready(None));
            assert_eq!(api.sinces(from), [Some(1040); 7], "hidden");
            assert!(FakeSeries::heights_at(series).is_empty());
            shown.set(true);
            asks.follow(&("zebrad-testnet".to_owned(), Span::H1, 0));
            assert_eq!(ask(), None);
            assert_eq!(api.sinces(from)[7..], [None; 7]);
            assert_eq!(FakeSeries::heights_at(series).len(), 5);

            // A failure streak reaches the banner once.
            api.failing.set(true);
            assert_eq!(
                ask().as_deref(),
                Some("Reading the stored history: timed out")
            );
            assert_eq!(ask(), None, "the same streak");
            api.failing.set(false);
            assert_eq!(ask(), None);
            api.failing.set(true);
            assert!(ask().is_some(), "a new streak");
            api.failing.set(false);

            // The page goes while an ask is out: it still lands; none is asked after, for a
            // node picked meanwhile neither.
            api.held.set(true);
            let mut out = pin!(asks.ask(api.call()));
            assert!(poll(out.as_mut()).is_pending());
            let count = api.count();
            asks.follow(&("zebrad-mainnet".to_owned(), Span::H1, 0));
            page.cleanup();
            api.held.set(false);
            assert_eq!(poll(out.as_mut()), Poll::Ready(None));
            assert_eq!(api.count(), count + 6, "the ask out, alone");
            let count = api.count();
            assert_eq!(ask(), None);
            assert_eq!(api.count(), count, "nothing is asked for a page that went");
        });
    }

    /// V4's review: the Dashboard on screen when Delete node data ended went on drawing the
    /// deleted chain. Its series asked only for the rows after those it had, the backend
    /// answered none (it forgot them), and an answer with no points changes none: the Height
    /// sparkline and its "+N", the Blocks behind and Peers charts and "At the tip for the whole
    /// range" stayed until another node or span was picked. The deletion now starts the series
    /// over, as another node does, and the whole span's answer replaces every line.
    #[test]
    fn deleted_node_data_starts_the_shown_dashboards_series_over() {
        let app = Owner::new();
        app.with(|| {
            let node = running_node("zebrad-mainnet", "Mainnet");
            let (tab, shown, range) = (
                RwSignal::new(Tab::Dashboard),
                RwSignal::new(true),
                RwSignal::new(Range::All),
            );
            let series = RwSignal::new(DashSeries::new("zebrad-mainnet", Span::All));
            let asks = SeriesAsks::new(tab, shown, RwSignal::new(node), range, series);
            let api = FakeSeries::default();
            // What the page's effect does with the wanted node and span (follow, then ask), or
            // its interval (the same: following the same ones again changes nothing).
            let follow_and_ask = || {
                let wanted = asks.wanted.get_untracked().expect("the page is on screen");
                asks.follow(&wanted);
                let mut ask = pin!(asks.ask(api.call()));
                assert_eq!(poll(ask.as_mut()), Poll::Ready(None));
            };
            follow_and_ask();
            assert_eq!(FakeSeries::heights_at(series), [1000.0, 1010.0]);
            let before = asks.wanted.get_untracked();
            // Settings > Delete node data succeeds, with the page on screen: the backend forgot
            // the node's series.
            api.forgotten.set(true);
            node.forget_chain();
            let from = api.count();
            follow_and_ask();
            assert_eq!(
                FakeSeries::heights_at(series),
                Vec::<f64>::new(),
                "no point of the deleted chain"
            );
            assert_eq!(api.sinces(from), [None; 7], "the whole span");
            assert_ne!(asks.wanted.get_untracked(), before, "the effect follows it");
        });
    }

    #[test]
    fn at_tip_needs_a_whole_drawable_window() {
        let tip = (0.0, Some(0.0));
        let no_height: &[crate::series::Point] = &[];
        assert!(!all_at_tip(&[tip], no_height), "one point draws nothing");
        assert!(all_at_tip(&[tip, (10.0, Some(1.0))], no_height));
        assert!(
            all_at_tip(&[tip, (5.0, None), (10.0, Some(0.0))], no_height),
            "a stop"
        );
        assert!(!all_at_tip(&[tip, (10.0, Some(20_000.0))], no_height));
        assert!(!all_at_tip(&[tip, (10.0, None)], no_height));
        assert!(!all_at_tip(&[], no_height));
    }

    /// A synced node reads a few blocks behind zebrad's estimate whenever its newest block is a
    /// few minutes old: at a progress of 99.99 % or more it is at the tip, as the hero says.
    #[test]
    fn at_tip_counts_zebrads_progress() {
        let heights = [
            (0.0, Some(3_100_000.0)),
            (10.0, Some(3_100_000.0)),
            (20.0, Some(3_100_001.0)),
        ];
        let behind = [(0.0, Some(0.0)), (10.0, Some(3.0)), (20.0, Some(0.0))];
        assert!(all_at_tip(&behind, &heights));
        assert!(
            !all_at_tip(&behind, &[]),
            "without the height, within a block"
        );
        let catching_up = [(0.0, Some(0.0)), (10.0, Some(400.0)), (20.0, Some(0.0))];
        assert!(!all_at_tip(&catching_up, &heights), "99.987 %");
        // A height between two of its points is the line's there.
        assert!(all_at_tip(&[(5.0, Some(3.0)), (15.0, Some(2.0))], &heights));
        // Early in a sync, 3 blocks are far from 99.99 %.
        let early = [(0.0, Some(1_000.0)), (10.0, Some(1_000.0))];
        assert!(!all_at_tip(&[(0.0, Some(0.0)), (10.0, Some(3.0))], &early));
    }

    #[test]
    fn frame_texts() {
        // The resources card's tests cover the three cases of `DashSeries::empty_text`.
        assert_eq!(
            DashSeries::new("zebrad-mainnet", Span::H1).empty_text(
                &[SeriesKind::Behind],
                false,
                Range::Hour1,
                "Collecting samples"
            ),
            "Collecting samples… updates every 30 s"
        );
        assert_eq!(
            grafana_line_text(true, NodeKind::Zebrad),
            "Detailed charts of zebrad's metrics live in the Grafana tab."
        );
        assert_eq!(
            grafana_line_text(true, NodeKind::Zakura),
            "Detailed charts of zakurad's metrics live in the Grafana tab."
        );
        assert!(grafana_line_text(false, NodeKind::Zakura).starts_with("Grafana is optional"));
    }
}
