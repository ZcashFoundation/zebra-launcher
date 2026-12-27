//! The Compare page (docs/PERF.md, "The Compare page"): the network shown's nodes side by side.
//! Its sections, in order: Efficiency from the status document ([`efficiency`]), the cost over
//! the same blocks on demand ([`common`]), then block arrival and `getblock` against a
//! baseline, as perf.zfnd.org measures them, or one card that says why there are none. While on
//! screen it asks for the network's page (`get_perf_view`) every [`ASK_EVERY`], with only the
//! points it lacks, and takes an answer only when its `rev` or `seq` moved, so an answer
//! repeated (the website's) re-renders nothing. Its parts by block are in [`blocks`].

mod blocks;
mod common;
mod efficiency;

use std::time::{Duration, UNIX_EPOCH};

use launcher_types::{
    Network, NodeId, Phase, Settings,
    herd::HerdView,
    perf::{POINTS, PerfView, Point},
    status::{PerfNode, PerfStatus},
};
use leptos::{prelude::*, task::spawn_local};
use wasm_bindgen::JsCast;

use crate::{
    api::{self, ApiResult},
    app::{AppState, Tab},
    backend,
    charts::{ChartData, Series, Unit, XKind, line_chart::LineChart, node_class},
    components::{file_tag::file_tag, log_insights::local_hhmm},
    format::{is_synced, share},
    node_state::NodeState,
    node_summary::summarize,
    pages::{dashboard::ask_while, overview, settings::MEASURE_SWITCH_ID},
};
use launcher_types::thousands;

pub use efficiency::Group;

/// How often the page asks for the network's page while it is shown.
const ASK_EVERY: Duration = Duration::from_secs(30);

/// The network of the page held, and its newest answer with the points merged.
type Held = Option<(Network, PerfView)>;

/// What an answer did to the page held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Landed {
    /// Nothing: the same `rev` and `seq`, and no new point.
    Same,
    Changed,
    /// A new `rev` answered an ask with `since`: its points are partial, so ask without one.
    AskAgain,
}

/// The `since` of an ask about `network`: the highest `seq` among the points held for it.
fn since_of(held: &Held, network: Network) -> Option<u64> {
    let (_, page) = held.as_ref().filter(|(on, _)| *on == network)?;
    page.points.iter().map(|point| point.seq).max()
}

/// Takes `answer`, to an ask about `network` with `since`, into `held`. The same `rev` keeps the
/// points held and merges the new ones by `seq`; another `rev` (or another network) replaces the
/// page, but only when nothing was left out by `since`.
fn land(held: &mut Held, network: Network, since: Option<u64>, answer: Option<PerfView>) -> Landed {
    let Some(mut new) = answer else {
        return match held.take() {
            Some(_) => Landed::Changed,
            None => Landed::Same,
        };
    };
    let known = since_of(held, network);
    match held {
        Some((on, page)) if *on == network && page.rev == new.rev => {
            let fresh = |point: &Point| known.is_none_or(|known| point.seq > known);
            if page.summary.seq == new.summary.seq && !new.points.iter().any(fresh) {
                return Landed::Same;
            }
            merge(&mut page.points, std::mem::take(&mut new.points));
            new.points = std::mem::take(&mut page.points);
            *page = new;
            Landed::Changed
        }
        _ if since.is_some() => Landed::AskAgain,
        _ => {
            *held = Some((network, new));
            Landed::Changed
        }
    }
}

/// Merges `new` into `points` by `seq` (a new point replaces the one held with its `seq`), in
/// the backend's order, by time, keeping the newest [`POINTS`].
fn merge(points: &mut Vec<Point>, new: Vec<Point>) {
    points.retain(|point| new.iter().all(|other| other.seq != point.seq));
    points.extend(new);
    points.sort_by_key(|point| (point.at_ms, point.seq));
    points.drain(..points.len().saturating_sub(POINTS));
}

/// What the page knows of whether a network is measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Measured {
    /// Nothing: no answer about the network yet, or only failed asks.
    Unknown,
    /// Its last answer was `null`: no record yet, whether or not it is measured now.
    NoRecord,
    /// A page is held for it: the page's `summary.measuring`.
    Page(bool),
}

/// The page apart from its view and timer, so a native test can drive it.
#[derive(Clone, Copy)]
struct PerfPage {
    /// The network to ask about: the one shown, while the page is on screen in a shown window.
    wanted: Memo<Option<Network>>,
    held: RwSignal<Held>,
    /// Each network's last answer: whether it had records, for the banner.
    answers: RwSignal<Vec<(Network, bool)>>,
    /// An ask is out: one at a time, so answers land in the order they were asked for.
    out: StoredValue<bool>,
    /// Why the last ask failed, shown on the page until an ask succeeds; `None` after a success.
    failed: RwSignal<Option<String>>,
}

impl PerfPage {
    fn new(tab: RwSignal<Tab>, shown: RwSignal<bool>, network: RwSignal<Network>) -> Self {
        let on_screen = move || tab.get() == Tab::Performance && shown.get();
        PerfPage {
            wanted: Memo::new(move |_| on_screen().then(|| network.get())),
            held: RwSignal::new(None),
            answers: RwSignal::new(Vec::new()),
            out: StoredValue::new(false),
            failed: RwSignal::new(None),
        }
    }

    /// Notes whether `network` has records.
    fn note(self, network: Network, has: bool) {
        self.answers.try_maybe_update(|answers| {
            let changed = !answers.contains(&(network, has));
            answers.retain(|(known, _)| *known != network);
            answers.push((network, has));
            (changed, ())
        });
    }

    /// What the page knows of `network`'s measuring, tracked.
    fn measured(self, network: Network) -> Measured {
        let no_record = |answers: &Vec<_>| answers.contains(&(network, false));
        match self.read(network, |view| view.summary.measuring) {
            Some(measuring) => Measured::Page(measuring),
            None if self.answers.with(no_record) => Measured::NoRecord,
            None => Measured::Unknown,
        }
    }

    /// `read` of the page held when it is `network`'s, tracked.
    fn read<R>(self, network: Network, read: impl FnOnce(&PerfView) -> R) -> Option<R> {
        let page = |held: &Held| Some(read(&held.as_ref().filter(|(on, _)| *on == network)?.1));
        self.held.with(page)
    }

    /// Asks with `call` for the wanted network's page, with the `since` of the points held, and
    /// lands the answer: at once again without `since` when its `rev` is new, and for the
    /// network wanted now when it changed meanwhile. Nothing is asked while an ask is out, nor
    /// once the page went. A failure stays on the page, in [`Self::failed`], until an ask
    /// succeeds: it concerns this page only, so it does not take the app's error banner.
    async fn ask(self, call: impl AsyncFn(Network, Option<u64>) -> ApiResult<Option<PerfView>>) {
        if self.out.try_get_value() != Some(false) {
            return;
        }
        self.out.set_value(true);
        let mut fresh = false;
        while let Some(network) = self.wanted.try_get_untracked().flatten() {
            let held = |held: &Held| since_of(held, network).filter(|_| !fresh);
            let since = self.held.with_untracked(held);
            let result = call(network, since).await;
            let failed = result.as_ref().err().map(ToString::to_string);
            self.failed
                .try_maybe_update(|was| (*was != failed, *was = failed));
            let landed = match result {
                Ok(answer) => {
                    self.note(network, answer.is_some());
                    let land = |held: &mut Held| {
                        let landed = land(held, network, since, answer);
                        (landed == Landed::Changed, landed)
                    };
                    self.held.try_maybe_update(land)
                }
                Err(_) => None,
            };
            fresh = landed == Some(Landed::AskAgain);
            let moved = self.wanted.try_get_untracked().flatten() != Some(network);
            if !(fresh || moved) {
                break;
            }
        }
        self.out.try_set_value(false);
    }
}

/// `settings` with `network`'s baseline set to `node`: the baseline picker's write, which changes
/// nothing else.
fn with_baseline(mut settings: Settings, network: Network, node: NodeId) -> Settings {
    let baselines = &mut settings.perf.baseline;
    let slot = match network {
        Network::Mainnet => &mut baselines.mainnet,
        Network::Testnet => &mut baselines.testnet,
    };
    *slot = Some(node);
    settings
}

/// The nodes of a network that measuring needs: synced (their last answer at the tip) and
/// answering RPC now, each counted on its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Ready {
    synced: usize,
    answering: usize,
}

/// The nodes measuring needs: 2 synced nodes that answer RPC.
const NEEDED: usize = 2;

/// Why the network shows no block timings now.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Cause {
    /// Measuring is off in Zeal settings, which the page links to.
    Off,
    /// Anything else, in words.
    Text(String),
}

/// Why nothing is measured on `network` now; `None` while it is, and while the page knows
/// nothing of it and enough nodes are ready.
fn cause(
    enabled: bool,
    split: bool,
    measured: Measured,
    ready: Ready,
    network: Network,
) -> Option<Cause> {
    let short = ready.synced < NEEDED || ready.answering < NEEDED;
    let text = match (enabled, split, measured) {
        (false, _, _) => return Some(Cause::Off),
        (true, true, _) => format!("Measuring is paused: chain split on {network}."),
        (true, false, Measured::Page(false) | Measured::NoRecord | Measured::Unknown) if short => {
            format!(
                "Needs {NEEDED} synced nodes on {network} that answer RPC: {} synced, {} answering.",
                ready.synced, ready.answering
            )
        }
        (true, false, Measured::Page(false)) => {
            format!("Measuring starts once {NEEDED} synced nodes on {network} keep answering.")
        }
        (true, false, Measured::NoRecord) => format!(
            "No block measured yet on {network}. The charts appear after the first measurement."
        ),
        (true, false, Measured::Page(true) | Measured::Unknown) => return None,
    };
    Some(Cause::Text(text))
}

/// The cause for the network shown: the herd's events (up to once a second), the clock and new
/// records leave it while its words stay, so its live region is not inserted again.
fn warning(
    page: PerfPage,
    network: RwSignal<Network>,
    settings: RwSignal<Option<Settings>>,
    herds: RwSignal<Vec<HerdView>>,
    ready: Signal<Ready>,
) -> Memo<Option<Cause>> {
    Memo::new(move |_| {
        let network = network.get();
        let enabled = settings.with(|s| s.as_ref().is_none_or(|s| s.perf.enabled));
        let split = |herd: &HerdView| herd.network == network && !herd.splits.is_empty();
        let split = herds.with(|herds| herds.iter().any(split));
        cause(enabled, split, page.measured(network), ready.get(), network)
    })
}

/// The network shown's nodes that measuring needs, from their phase and newest answer.
fn ready(state: AppState) -> Memo<Ready> {
    Memo::new(move |_| {
        let (now, woke_at) = (state.now.get(), state.woke_at.get());
        let one = |node: &NodeState| {
            let running = node.status.with(|s| s.phase == Phase::Running);
            node.status.with(|status| {
                node.stats.with(|stats| {
                    let answering = summarize(status, stats.as_ref(), now, woke_at)
                        .progress
                        .is_some();
                    let at_tip = stats
                        .as_ref()
                        .is_some_and(|stats| is_synced(stats.verification_progress));
                    (running && at_tip, answering)
                })
            })
        };
        let counts = state.scoped_nodes().iter().map(one).collect::<Vec<_>>();
        Ready {
            synced: counts.iter().filter(|(synced, _)| *synced).count(),
            answering: counts.iter().filter(|(_, answering)| *answering).count(),
        }
    })
}

/// Opens Zeal settings at the switch that turns measuring on (or its line, for a viewer).
fn open_measuring(state: AppState) {
    state.tab.set(Tab::Settings);
    request_animation_frame(|| {
        let document = web_sys::window().and_then(|window| window.document());
        let Some(line) = document.and_then(|d| d.get_element_by_id(MEASURE_SWITCH_ID)) else {
            return;
        };
        let input = line.query_selector("input").ok().flatten();
        match input.and_then(|input| input.dyn_into::<web_sys::HtmlElement>().ok()) {
            Some(input) => drop(input.focus()),
            None => line.scroll_into_view(),
        }
    });
}

/// Why nothing is measured where headless.toml turns measuring off: Zeal settings cannot.
const OFF_IN_FILE: &str = "Arrival measuring is off in headless.toml ([perf] enabled)";

/// The words of `cause`, linking to the measuring switch when it is off, or naming
/// headless.toml when the file sets it.
fn cause_view(state: AppState, cause: Cause) -> AnyView {
    match cause {
        Cause::Off if state.owns.with(|owns| owns.perf) => OFF_IN_FILE.into_any(),
        Cause::Off => view! {
            "Arrival measuring is off · "
            <button type="button" class="link" on:click=move |_| open_measuring(state)>"Zeal settings"</button>
        }
        .into_any(),
        Cause::Text(text) => text.into_any(),
    }
}

/// "Updated 14:05 · probes every 1 s": the newest record's time and the probes' tick.
fn updated_text(summary: &PerfStatus) -> String {
    let newest = UNIX_EPOCH.checked_add(Duration::from_secs(summary.window[1]));
    let tick = f64::from(summary.tick_ms) / 1_000.0;
    let at = newest.map_or_else(|| "—".to_owned(), local_hhmm);
    format!("Updated {at} · probes every {tick} s")
}

/// `value` in ms with `decimals`, whole ms with thousands separators as the headline's, or "—".
fn ms(value: Option<f64>, decimals: usize) -> String {
    let text = |v: f64| match decimals {
        // Cast: a lag is not negative, and `as` saturates.
        0 => format!("{} ms", thousands(v.round() as u64)),
        _ => format!("{v:.decimals$} ms"),
    };
    value.map_or_else(|| "—".to_owned(), text)
}

/// A measure's cell for a node.
type Measure = fn(&PerfNode) -> String;
/// A table's rows: a label, and a cell per column.
pub(crate) type Rows = Vec<(String, Vec<String>)>;

fn count(n: usize) -> String {
    // Cast: a count of blocks fits a u64.
    thousands(n as u64)
}

/// The share of a node's lags at `ticks` (3: 3 or more).
fn at_ticks(node: &PerfNode, ticks: usize) -> String {
    (node.lag.shares).map_or_else(|| "—".to_owned(), |shares| share(shares[ticks]))
}

/// The arrival table (the 24 h window, each node over its own blocks), with the peers.
const ARRIVAL: [(&str, Measure); 7] = [
    // A Testnet miner shows its own blocks at once: its arrival is never timed.
    ("Blocks", |n| {
        if n.mines {
            "mines: arrival not compared".to_owned()
        } else {
            count(n.lag.n)
        }
    }),
    ("Mean lag", |n| ms(n.lag.mean_ms, 0)),
    ("At 0 ticks", |n| at_ticks(n, 0)),
    ("At 1 tick", |n| at_ticks(n, 1)),
    ("At 2 ticks", |n| at_ticks(n, 2)),
    ("At 3 ticks or more", |n| at_ticks(n, 3)),
    ("Median peers", |n| {
        n.peers_median.map_or("—".into(), |p| format!("{p:.1}"))
    }),
];

/// The `getblock` table (the 24 h window, over the common block set).
const GETBLOCK: [(&str, Measure); 6] = [
    ("Blocks", |n| count(n.getblock_ms.n)),
    ("Mean", |n| ms(n.getblock_ms.mean, 2)),
    ("Median", |n| ms(n.getblock_ms.median, 2)),
    ("Mode", |n| ms(n.getblock_ms.mode, 2)),
    ("95th percentile", |n| ms(n.getblock_ms.p95, 2)),
    ("99th percentile", |n| ms(n.getblock_ms.p99, 2)),
];

/// The reliability table: the node's blocks, probes and `getblock` failures.
const RELIABILITY: [(&str, Measure); 7] = [
    ("Seen", |n| count(n.seen)),
    ("Untimed", |n| count(n.untimed)),
    ("Missing", |n| count(n.missing)),
    ("Probes", |n| thousands(n.probes.ok)),
    ("Probe errors · timeouts", |n| {
        format!("{} · {}", n.probes.errors, n.probes.timeouts)
    }),
    ("Mean probe time", |n| ms(n.probes.mean_rtt_ms, 2)),
    ("getblock errors · timeouts · skipped", |n| {
        let fail = n.getblock_fail;
        format!("{} · {} · {}", fail.errors, fail.timeouts, fail.skipped)
    }),
];

/// `measures` of `ids`' nodes, "—" for a node without figures.
fn rows(summary: &PerfStatus, ids: &[NodeId], measures: &[(&'static str, Measure)]) -> Rows {
    let cells = |cell: Measure| {
        let of = |id| summary.nodes.get(id).map_or_else(|| "—".to_owned(), cell);
        ids.iter().map(of).collect()
    };
    let row = |&(label, cell): &(&'static str, Measure)| (label.to_owned(), cells(cell));
    measures.iter().map(row).collect()
}

/// A table with `names` over its columns, and its rows' labels under `corner`; wider than its
/// card, it scrolls sideways.
pub(crate) fn node_table(corner: &'static str, names: Vec<String>, rows: Rows) -> impl IntoView {
    view! {
        <div class="table-scroll"><table class="chart-table">
            <thead>
                <tr>
                    <th scope="col">{corner}</th>
                    {names.into_iter().map(|name| view! { <th scope="col">{name}</th> }).collect_view()}
                </tr>
            </thead>
            <tbody>
                {rows.into_iter().map(|(label, cells)| view! {
                    <tr>
                        <th scope="row">{label}</th>
                        {cells.into_iter().map(|cell| view! { <td>{cell}</td> }).collect_view()}
                    </tr>
                }).collect_view()}
            </tbody>
        </table></div>
    }
}

/// `id`'s node's name, tracked; its id once it is gone.
pub(crate) fn node_name(state: AppState, id: &NodeId) -> String {
    let named = |nodes: &Vec<NodeState>| nodes.iter().find(|node| node.id() == *id).copied();
    let name = |node: NodeState| node.info.with(|info| info.name.clone());
    state.nodes.with(named).map_or_else(|| id.to_string(), name)
}

/// Which section a headline line belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Arrival,
    Getblock,
}

/// Each comparator against the baseline in the digest's words, for `part`: "{baseline} vs
/// {comparator}: …".
fn headline(state: AppState, view: &PerfView, part: Part) -> Vec<String> {
    let Some(base) = view.summary.baseline.as_ref() else {
        return Vec::new();
    };
    let base = node_name(state, base);
    let line = |id: &NodeId| {
        let line = view.headline.get(id)?;
        let words = match part {
            Part::Arrival => line.arrival.clone(),
            Part::Getblock => format!("{}. {}", line.getblock, line.saving),
        };
        Some(format!("{base} vs {}: {words}", node_name(state, id)))
    };
    view.ids.iter().filter_map(line).collect()
}

/// The Block arrival and getblock cards (24 h), each beside its chart once a block is charted,
/// then reliability and the tables by block.
fn timings(state: AppState, view: &PerfView, charts: [Memo<ChartData>; 2]) -> AnyView {
    let names: Vec<String> = view.ids.iter().map(|id| node_name(state, id)).collect();
    let (summary, ids) = (&view.summary, &view.ids);
    let common = count(summary.common_n);
    let (stale, split, dropped) = (summary.stale, summary.split, summary.dropped);
    let charted = !view.points.is_empty();
    let lines = |part| {
        headline(state, view, part)
            .into_iter()
            .map(|line| view! { <p>{line}</p> })
            .collect_view()
    };
    let [arrival, getblock] = charts;
    view! {
        <div class="chart-grid">
            <section class="card overview-table" aria-labelledby="compare-arrival">
                <h3 id="compare-arrival">"Block arrival (24 h)"</h3>
                {lines(Part::Arrival)}
                {node_table("", names.clone(), rows(summary, ids, &ARRIVAL))}
            </section>
            {charted.then(|| view! {
                <LineChart
                    title="Arrival lag"
                    subtitle="Each block's lag (dots) and the mean of its last 15 (line)"
                    data=arrival
                    empty="No block measured yet."
                    unit=Unit::Ms
                    from_zero=true
                    separate=true
                    dots=true
                />
            })}
        </div>
        <div class="chart-grid">
            <section class="card overview-table" aria-labelledby="compare-getblock">
                <h3 id="compare-getblock">"getblock (24 h)"</h3>
                {lines(Part::Getblock)}
                <p class="muted">{format!("Over the {common} blocks every measured node has a time for.")}</p>
                {node_table("", names.clone(), rows(summary, ids, &GETBLOCK))}
            </section>
            {charted.then(|| view! {
                <LineChart
                    title="getblock"
                    subtitle="Each block's time (dots) and the median of its last 15 (line), log scale"
                    data=getblock
                    empty="No block measured yet."
                    unit=Unit::Ms
                    y_log=true
                    separate=true
                    dots=true
                />
            })}
        </div>
        <div class="overview-tables">
            <section class="card overview-table" aria-labelledby="compare-reliability">
                <h3 id="compare-reliability">"Reliability (24 h)"</h3>
                {node_table("", names, rows(summary, ids, &RELIABILITY))}
                <p class="muted">{format!("Stale blocks {stale} · split {split} · sightings dropped {dropped}")}</p>
            </section>
        </div>
        <div class="overview-tables">{blocks::tables(state, view)}</div>
    }
    .into_any()
}

/// A per-block chart of the page's points: per node (`names` in the page's order) its values as
/// dots, then their trend as a line, both in the node's colour. `[value, trend]` are their places
/// in a point's node: the lag and its rolling mean, or the `getblock` time and its rolling
/// median; `what` names the trend.
fn per_block(
    view: &PerfView,
    names: &[String],
    [value, trend]: [usize; 2],
    what: &str,
) -> ChartData {
    let points = &view.points;
    // Cast: Unix ms are below 2^53, exact in an f64.
    let xs = points.iter().map(|p| p.at_ms as f64 / 1_000.0).collect();
    let values = |j: usize, at: usize| -> Vec<f64> {
        let of = |p: &Point| p.nodes.get(j).copied().flatten()?[at];
        points
            .iter()
            .map(|p| of(p).map_or(f64::NAN, f64::from))
            .collect()
    };
    let series = names.iter().enumerate().flat_map(|(j, name)| {
        let (name, class) = (name.clone(), node_class(j));
        let named = format!("{name} · {what}");
        [(name, value), (named, trend)].map(|(name, at)| Series {
            name,
            class,
            values: values(j, at),
        })
    });
    ChartData {
        x_kind: XKind::Time,
        xs,
        series: series.collect(),
    }
}

/// The baseline the picker shows: the one set for the network when it names a node of `view`,
/// else the one the figures took.
fn picked(set: Option<NodeId>, view: &PerfView) -> Option<NodeId> {
    set.filter(|id| view.ids.contains(id))
        .or_else(|| view.summary.baseline.clone())
}

/// The baseline picker's nodes, each with its name, and the baseline it shows.
type Choice = (Vec<(NodeId, String)>, Option<NodeId>);

/// The baseline picker's choice while a page of the network shown is held: a new record leaves
/// it, so the picker is built again only when its nodes or the pick change, not under a user on
/// it.
fn choice(
    page: PerfPage,
    network: RwSignal<Network>,
    settings: RwSignal<Option<Settings>>,
    name: impl Fn(&NodeId) -> String + Send + Sync + 'static,
) -> Memo<Option<Choice>> {
    Memo::new(move |_| {
        let network = network.get();
        let set = settings.with(|s| s.as_ref()?.perf.baseline.of(network).cloned());
        page.read(network, |view| {
            let named = view.ids.iter().map(|id| (id.clone(), name(id)));
            (named.collect(), picked(set, view))
        })
    })
}

#[component]
pub fn Performance() -> impl IntoView {
    let state = AppState::get();
    let page = PerfPage::new(state.tab, state.shown, state.network);
    let ask = move |_: &Network| {
        spawn_local(async move {
            let call = async |network, since| api::get_perf_view(network, since).await;
            page.ask(call).await;
        });
    };
    ask_while(page.wanted, ASK_EVERY, ask, ask);
    // A failed read concerns this page only: it stays here, with a retry, not in the app's banner.
    let failed = move || {
        let error = page.failed.get()?;
        let retry = move |_| ask(&state.network.get_untracked());
        Some(view! {
            <div class="banner banner-error" role="alert" title=error>
                "Could not read block timings · "
                <button type="button" class="link" on:click=retry>"Retry"</button>
            </div>
        })
    };
    // A pick that was not stored (another tab saved meanwhile, or a reload made `[perf]`
    // headless.toml's): the picker goes back to the baseline stored, which no signal it follows changed.
    let unsaved = Trigger::new();
    let pick = move |event: leptos::ev::Event| {
        let network = state.network.get_untracked();
        let Some(node) = NodeId::new(event_target_value(&event)) else {
            return;
        };
        spawn_local(async move {
            let saved = async {
                let settings = with_baseline(api::get_settings().await?, network, node);
                api::set_settings(settings).await
            };
            match saved.await {
                Ok(stored) => state.settings.set(Some(stored)),
                Err(error) => {
                    unsaved.notify();
                    state.report("Saving the baseline", Err(error));
                }
            }
        });
    };
    let ready = ready(state);
    let warning = warning(
        page,
        state.network,
        state.settings,
        state.herds,
        ready.into(),
    );
    let updated =
        Memo::new(move |_| page.read(state.network.get(), |view| updated_text(&view.summary)));
    let choice = choice(page, state.network, state.settings, move |id| {
        node_name(state, id)
    });
    // The per-block charts, built again with each new record and each name.
    let chart = move |at: [usize; 2], what: &'static str| {
        let build = move |view: &PerfView| {
            let names: Vec<String> = view.ids.iter().map(|id| node_name(state, id)).collect();
            per_block(view, &names, at, what)
        };
        Memo::new(move |_| page.read(state.network.get(), build).unwrap_or_default())
    };
    let charts = [chart([0, 1], "mean of 15"), chart([2, 3], "median of 15")];
    // The status document, for the nodes' efficiency and peer figures.
    let doc = overview::status_doc(Memo::new(move |_| {
        (state.tab.get() == Tab::Performance && state.shown.get()).then_some(())
    }));
    // The baseline: a picker for those who may change it, its name for a viewer and where
    // headless.toml sets `[perf]`.
    let baseline = move || {
        let (named, picked) = choice.get()?;
        let file = state.owns.with(|owns| owns.perf);
        if !backend::can_write() || file {
            let name = named
                .into_iter()
                .find(|(id, _)| picked.as_ref() == Some(id))
                .map(|(_, name)| name)?;
            return Some(
                view! {
                    <p class="overview-line">{format!("Baseline: {name}")}{file.then(file_tag)}</p>
                }
                .into_any(),
            );
        }
        let options = named.into_iter().map(|(id, name)| {
            let selected = picked.as_ref() == Some(&id);
            view! { <option value=id.to_string() selected=selected>{name}</option> }
        });
        let stored = picked
            .as_ref()
            .map_or_else(String::new, ToString::to_string);
        let value = move || {
            unsaved.track();
            stored.clone()
        };
        Some(
            view! {
                <label class="field">
                    <span>"Baseline"</span>
                    <select on:change=pick prop:value=value>{options.collect_view()}</select>
                </label>
            }
            .into_any(),
        )
    };
    // Block arrival and getblock: their sections once the network has a page, else one card
    // that says why not.
    let held = Memo::new(move |_| page.read(state.network.get(), |_| ()).is_some());
    let timings = move || {
        if !held.get() {
            let text = move || match warning.get() {
                Some(cause) => cause_view(state, cause),
                None => "Reading block timings…".into_any(),
            };
            return view! {
                <section class="card compare-empty" aria-labelledby="compare-timings">
                    <h3 id="compare-timings">"Block arrival and getblock"</h3>
                    <p role="status">{text}</p>
                </section>
            }
            .into_any();
        }
        let banner = move || {
            let cause = warning.get()?;
            Some(
                view! { <p class="banner banner-warn" role="status">{cause_view(state, cause)}</p> },
            )
        };
        view! {
            <div class="overview-head">
                <div>{move || updated.get().map(|text| view! { <p class="overview-line">{text}</p> })}{baseline}</div>
            </div>
            {banner}
            {move || page.read(state.network.get(), |view| timings(state, view, charts))}
        }
        .into_any()
    };
    view! {
        <div class="overview compare">
            <efficiency::NodeTable doc />
            <common::CommonRange />
            {failed}
            {timings}
            <details class="card compare-method">
                <summary>"How this is measured"</summary>
                <ul class="muted">
                    <li>"Each synced node is asked for its tip on one grid of ticks; a block's time on a node is the first tick that shows it, as visible over RPC."</li>
                    <li>"Arrival is a node's lag behind the first node that showed the block, in whole ticks; getblock is the round trip of one call per new block, over the blocks every measured node has a time for."</li>
                    <li>"The baseline is compared with each other node over the blocks both measured; stale and split blocks are left out."</li>
                    <li>"Mode is the half-sample mode: the densest half of the times, halved until 3 remain. Percentiles need at least 100 blocks."</li>
                    <li>"A node's figures restart when its build changes."</li>
                    <li>"The nodes share one machine, its cores and its network, and their peer counts differ."</li>
                </ul>
            </details>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        pin::pin,
        task::{Context, Poll, Waker},
        time::SystemTime,
    };

    use launcher_types::status::{Fails, LagStatus, Probes};

    use super::*;

    fn id(id: &str) -> NodeId {
        NodeId::new(id).expect("the tests' ids are valid slugs")
    }

    /// A page at `rev` and `seq` with points of these `(seq, at_ms)`.
    fn view(rev: u64, seq: u64, points: &[(u64, u64)]) -> PerfView {
        let point = |&(seq, at_ms): &(u64, u64)| Point {
            seq,
            at_ms,
            height: 1,
            nodes: vec![],
        };
        PerfView {
            rev,
            summary: PerfStatus {
                measuring: true,
                tick_ms: 1_000,
                baseline: Some(id("zebrad-a")),
                seq,
                blocks: 0,
                common_n: 0,
                window: [0, 0],
                busy_cores_median: None,
                stale: 0,
                split: 0,
                dropped: 0,
                min_n: 100,
                nodes: BTreeMap::new(),
                comparisons: BTreeMap::new(),
            },
            headline: BTreeMap::new(),
            ids: vec![id("zebrad-a"), id("zakura-b")],
            points: points.iter().map(point).collect(),
            by_size: vec![],
            by_tx: vec![],
            latest: vec![],
        }
    }

    fn seqs(held: &Held) -> Vec<u64> {
        let (_, page) = held.as_ref().expect("a page is held");
        page.points.iter().map(|point| point.seq).collect()
    }

    /// Runs `ask`, whose fake call answers at once.
    fn ready<T>(ask: impl Future<Output = T>) -> T {
        match pin!(ask).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("the fake call answers at once"),
        }
    }

    #[test]
    fn the_points_merge_by_seq_in_time_order_keeping_the_newest_720() {
        let mut held = None;
        let first = Some(view(7, 3, &[(1, 100), (2, 200), (3, 300)]));
        assert_eq!(
            land(&mut held, Network::Mainnet, None, first),
            Landed::Changed
        );
        assert_eq!(since_of(&held, Network::Mainnet), Some(3));
        assert_eq!(since_of(&held, Network::Testnet), None, "another network's");
        // Seq 5 finalized before seq 4 but its block came first: the time orders them.
        let next = Some(view(7, 5, &[(5, 350), (4, 400)]));
        assert_eq!(
            land(&mut held, Network::Mainnet, Some(3), next),
            Landed::Changed
        );
        assert_eq!(seqs(&held), [1, 2, 3, 5, 4]);
        // A point sent again replaces the one held.
        let mut points = vec![view(7, 5, &[(1, 100), (2, 200)]).points.remove(1)];
        merge(&mut points, view(7, 5, &[(2, 250)]).points);
        assert_eq!((points.len(), points[0].at_ms), (1, 250));
        // Only the newest 720 stay.
        let many: Vec<(u64, u64)> = (1..=800).map(|seq| (seq, seq * 10)).collect();
        let mut points = Vec::new();
        merge(&mut points, view(7, 800, &many).points);
        assert_eq!(points.len(), POINTS);
        assert_eq!(points[0].seq, 81);
    }

    /// The web case: the website's poll repeats the page every 5 s, and an answer with the same
    /// `rev` and `seq` and no new point leaves the page held, whose readers do not run again.
    #[test]
    fn a_repeated_answer_re_renders_nothing() {
        let (tab, shown) = (RwSignal::new(Tab::Performance), RwSignal::new(true));
        let page = PerfPage::new(tab, shown, RwSignal::new(Network::Mainnet));
        let renders = RwSignal::new(0);
        let seq = Memo::new(move |_| {
            renders.update_untracked(|n| *n += 1);
            page.held
                .with(|held| held.as_ref().map(|(_, page)| page.summary.seq))
        });
        let answers = RefCell::new(vec![
            view(7, 3, &[(1, 100), (2, 200), (3, 300)]),
            view(7, 3, &[]),
            view(7, 3, &[]),
        ]);
        let call = async |_, _| Ok(Some(answers.borrow_mut().remove(0)));
        ready(page.ask(call));
        assert_eq!((seq.get(), renders.get_untracked()), (Some(3), 1));
        ready(page.ask(call));
        ready(page.ask(call));
        assert_eq!(
            (seq.get(), renders.get_untracked()),
            (Some(3), 1),
            "no new run"
        );
        assert_eq!(page.answers.get_untracked(), [(Network::Mainnet, true)]);
    }

    /// A new `rev` makes the points start over: an answer to an ask with `since` is partial, so
    /// the page asks again at once without one.
    #[test]
    fn a_new_rev_asks_again_without_since() {
        let (tab, shown) = (RwSignal::new(Tab::Performance), RwSignal::new(true));
        let page = PerfPage::new(tab, shown, RwSignal::new(Network::Mainnet));
        page.held
            .set(Some((Network::Mainnet, view(7, 3, &[(3, 300)]))));
        let asked = RefCell::new(Vec::<(Network, Option<u64>)>::new());
        let call = async |network, since| {
            asked.borrow_mut().push((network, since));
            let points: &[(u64, u64)] = if since.is_some() {
                &[(4, 400)]
            } else {
                &[(2, 200), (4, 400)]
            };
            Ok(Some(view(8, 4, points)))
        };
        ready(page.ask(call));
        assert_eq!(
            asked.take(),
            [(Network::Mainnet, Some(3)), (Network::Mainnet, None)]
        );
        page.held
            .with_untracked(|held| assert_eq!(seqs(held), [2, 4]));
        // No record on the network: the page held goes.
        let none = async |_, _| Ok(None);
        ready(page.ask(none));
        assert_eq!(page.held.get_untracked(), None);
        assert_eq!(page.answers.get_untracked(), [(Network::Mainnet, false)]);
        // A failure stays on the page, not in the app's banner, until an ask succeeds; the
        // page held stays too.
        assert_eq!(page.failed.get_untracked(), None);
        let failing = async |_, _| Err(api::ApiError("down".into()));
        ready(page.ask(failing));
        assert_eq!(page.failed.get_untracked().as_deref(), Some("down"));
        ready(page.ask(failing));
        assert_eq!(page.failed.get_untracked().as_deref(), Some("down"));
        ready(page.ask(none));
        assert_eq!(page.failed.get_untracked(), None, "a success clears it");
    }

    /// Audit of M6: the per-block charts draw the page's points, a pair of lines per node in its
    /// colour, its values then their trend; a node without a value at a point is a gap there.
    #[test]
    fn the_per_block_charts_pair_each_nodes_values_with_their_trend() {
        let mut page = view(7, 3, &[(1, 100_000), (2, 125_000)]);
        page.points[0].nodes = vec![
            Some([Some(1_000.0), Some(1_000.0), Some(1.5), Some(1.5)]),
            None,
        ];
        page.points[1].nodes = vec![
            Some([Some(0.0), Some(500.0), None, Some(1.5)]),
            Some([Some(250.0), Some(250.0), Some(2.25), Some(2.25)]),
        ];
        let names = ["zebrad".to_owned(), "Zakura".to_owned()];
        let lags = per_block(&page, &names, [0, 1], "mean of 15");
        assert_eq!(
            (lags.x_kind, lags.xs.clone()),
            (XKind::Time, vec![100.0, 125.0])
        );
        let lines: Vec<(&str, &str)> = (lags.series.iter())
            .map(|s| (s.name.as_str(), s.class))
            .collect();
        assert_eq!(
            lines,
            [
                ("zebrad", "chart-series-1"),
                ("zebrad · mean of 15", "chart-series-1"),
                ("Zakura", "chart-series-2"),
                ("Zakura · mean of 15", "chart-series-2")
            ]
        );
        assert_eq!(lags.series[1].values, [1_000.0, 500.0]);
        assert!(lags.series[2].values[0].is_nan() && lags.series[2].values[1] == 250.0);
        let times = per_block(&page, &names, [2, 3], "median of 15");
        assert!(times.series[0].values[1].is_nan(), "no time");
        assert!(times.series[3].values[0].is_nan() && times.series[3].values[1] == 2.25);
    }

    #[test]
    fn the_baseline_picker_changes_only_the_baseline() {
        let mut settings = Settings {
            crawl_network: true,
            ..Settings::default()
        };
        settings.perf.enabled = false;
        settings.perf.baseline.mainnet = Some(id("zebrad-a"));
        let sent = with_baseline(settings.clone(), Network::Testnet, id("zakura-t"));
        let mut expected = settings.clone();
        expected.perf.baseline.testnet = Some(id("zakura-t"));
        assert_eq!(sent, expected);
        let sent = with_baseline(settings.clone(), Network::Mainnet, id("zakura-b"));
        assert_eq!(sent.perf.baseline.mainnet, Some(id("zakura-b")));
        assert_eq!(
            Settings {
                perf: settings.perf.clone(),
                ..sent
            },
            settings
        );
        // The picker shows the baseline set when it is a node of the page, else the figures'.
        let page = view(7, 3, &[]);
        assert_eq!(picked(Some(id("zakura-b")), &page), Some(id("zakura-b")));
        assert_eq!(picked(Some(id("gone")), &page), Some(id("zebrad-a")));
        assert_eq!(picked(None, &page), Some(id("zebrad-a")));
    }

    fn words(text: &str) -> Option<Cause> {
        Some(Cause::Text(text.to_owned()))
    }

    /// The empty-state card and the banner say why nothing is measured: measuring off (a link
    /// to Zeal settings), a split, too few synced nodes that answer RPC (counted), or no block
    /// yet.
    #[test]
    fn the_cause_says_why_nothing_is_measured() {
        let net = Network::Testnet;
        let ready = Ready {
            synced: 2,
            answering: 2,
        };
        assert_eq!(cause(true, false, Measured::Page(true), ready, net), None);
        assert_eq!(
            cause(false, true, Measured::Page(false), ready, net),
            Some(Cause::Off)
        );
        // Where headless.toml turns measuring off, the card names the file, not Zeal settings,
        // which cannot change it.
        assert!(OFF_IN_FILE.contains("headless.toml") && !OFF_IN_FILE.contains("settings"));
        assert_eq!(
            cause(true, true, Measured::Page(true), ready, net),
            words("Measuring is paused: chain split on Testnet.")
        );
        let short = Ready {
            synced: 2,
            answering: 0,
        };
        let needs =
            words("Needs 2 synced nodes on Testnet that answer RPC: 2 synced, 0 answering.");
        assert_eq!(cause(true, false, Measured::Page(false), short, net), needs);
        assert_eq!(cause(true, false, Measured::NoRecord, short, net), needs);
        assert_eq!(
            cause(true, false, Measured::Unknown, short, net),
            needs,
            "the nodes' own state says so before any answer"
        );
        assert_eq!(
            cause(true, false, Measured::Page(false), ready, net),
            words("Measuring starts once 2 synced nodes on Testnet keep answering.")
        );
        // S12 review: before any answer, and after a failed ask, the page knows nothing, and an
        // answer of `null` (no record yet, as in the first 10 minutes of measuring) is not "not
        // measuring".
        assert_eq!(cause(true, false, Measured::Unknown, ready, net), None);
        assert_eq!(
            cause(true, false, Measured::NoRecord, ready, net),
            words(
                "No block measured yet on Testnet. The charts appear after the first measurement."
            )
        );
        assert_eq!(
            cause(false, false, Measured::Unknown, short, net),
            Some(Cause::Off)
        );
    }

    /// S12 review: what the page knows of a network follows its answers: nothing before one or
    /// after only failures, no record after `null`, and the page's `measuring` once one is held.
    #[test]
    fn the_page_knows_a_networks_measuring_only_from_an_answer() {
        let (tab, shown) = (RwSignal::new(Tab::Performance), RwSignal::new(true));
        let page = PerfPage::new(tab, shown, RwSignal::new(Network::Testnet));
        let net = Network::Testnet;
        assert_eq!(page.measured(net), Measured::Unknown);
        let failing = async |_, _| Err(api::ApiError("down".into()));
        ready(page.ask(failing));
        assert_eq!(
            page.measured(net),
            Measured::Unknown,
            "a failure tells nothing"
        );
        ready(page.ask(async |_, _| Ok(None)));
        assert_eq!(page.measured(net), Measured::NoRecord);
        ready(page.ask(failing));
        assert_eq!(
            page.measured(net),
            Measured::NoRecord,
            "the last answer stands"
        );
        ready(page.ask(async |_, _| Ok(Some(view(7, 3, &[(3, 300)])))));
        assert_eq!(page.measured(net), Measured::Page(true));
        assert_eq!(page.measured(Network::Mainnet), Measured::Unknown);
    }

    /// S12 review: the banner, a live region, was inserted again with every herd event (up to
    /// once a second); it follows only its words.
    #[test]
    fn the_banner_changes_only_with_its_words() {
        let (tab, shown) = (RwSignal::new(Tab::Performance), RwSignal::new(true));
        let network = RwSignal::new(Network::Mainnet);
        let page = PerfPage::new(tab, shown, network);
        let herd = HerdView::off(Network::Mainnet, SystemTime::UNIX_EPOCH);
        let (settings, herds) = (RwSignal::new(None), RwSignal::new(vec![herd]));
        let ready = RwSignal::new(Ready {
            synced: 2,
            answering: 2,
        });
        let warning = warning(page, network, settings, herds, ready.into());
        let renders = RwSignal::new(0);
        let text = Memo::new(move |_| {
            renders.update_untracked(|n| *n += 1);
            warning.get()
        });
        assert_eq!(text.get(), None, "nothing known yet");
        let mut idle = view(7, 3, &[]);
        idle.summary.measuring = false;
        page.held.set(Some((Network::Mainnet, idle)));
        let needs = words("Measuring starts once 2 synced nodes on Mainnet keep answering.");
        assert_eq!(text.get(), needs);
        for secs in 1..=3 {
            let at = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
            herds.update(|herds| herds[0].updated_at = at);
            assert_eq!(text.get(), needs);
        }
        assert_eq!(renders.get_untracked(), 2, "no run for the herd's events");
        ready.set(Ready {
            synced: 2,
            answering: 2,
        });
        assert_eq!(renders.get_untracked(), 2, "no run for the same counts");
        let mut off = Settings::default();
        off.perf.enabled = false;
        settings.set(Some(off));
        assert_eq!(text.get(), Some(Cause::Off));
    }

    /// S12 review: the baseline picker was built again with every record, which took a user's
    /// focus off it or closed its open list; it follows only its nodes and the pick.
    #[test]
    fn a_new_record_leaves_the_baseline_picker() {
        let (tab, shown) = (RwSignal::new(Tab::Performance), RwSignal::new(true));
        let network = RwSignal::new(Network::Mainnet);
        let page = PerfPage::new(tab, shown, network);
        let settings = RwSignal::new(Some(Settings::default()));
        let choice = choice(page, network, settings, |id| id.to_string());
        let renders = RwSignal::new(0);
        let picked = Memo::new(move |_| {
            renders.update_untracked(|n| *n += 1);
            choice.get().map(|(named, picked)| (named.len(), picked))
        });
        page.held
            .set(Some((Network::Mainnet, view(7, 3, &[(3, 300)]))));
        assert_eq!(picked.get(), Some((2, Some(id("zebrad-a")))));
        let call = async |_, _| Ok(Some(view(7, 4, &[(4, 400)])));
        ready(page.ask(call));
        page.held
            .with_untracked(|held| assert_eq!(seqs(held), [3, 4]));
        assert_eq!(picked.get(), Some((2, Some(id("zebrad-a")))));
        assert_eq!(renders.get_untracked(), 1, "no run for a new record");
        settings.update(|s| {
            let s = s.as_mut().expect("the test's settings are loaded");
            s.perf.baseline.mainnet = Some(id("zakura-b"));
        });
        assert_eq!(picked.get(), Some((2, Some(id("zakura-b")))));
    }

    #[test]
    fn the_tables_have_a_cell_per_node_in_the_pages_order() {
        let node = PerfNode {
            mines: false,
            seen: 1_200,
            untimed: 2,
            missing: 0,
            peers_median: Some(8.0),
            lag: LagStatus {
                n: 1_198,
                mean_ms: Some(240.4),
                shares: Some([0.75, 0.25, 0.0, 0.0]),
            },
            getblock_ms: launcher_types::perf::Distribution {
                n: 1_150,
                mean: Some(1.624),
                median: Some(1.5),
                mode: Some(1.42),
                p95: None,
                p99: None,
            },
            getblock_fail: Fails {
                errors: 1,
                timeouts: 2,
                skipped: 3,
            },
            probes: Probes {
                ok: 86_390,
                errors: 0,
                timeouts: 1,
                mean_rtt_ms: Some(0.31),
            },
        };
        let mut summary = view(7, 3, &[]).summary;
        summary.nodes.insert(id("zakura-b"), node.clone());
        let ids = [id("zebrad-a"), id("zakura-b")];
        let rows: Rows = [
            rows(&summary, &ids, &ARRIVAL),
            rows(&summary, &ids, &GETBLOCK),
        ]
        .concat();
        let cells = |label: &str| {
            rows.iter()
                .find(|row| row.0 == label)
                .expect("a row")
                .1
                .clone()
        };
        assert_eq!(cells("Blocks"), ["—", "1,198"], "arrival's first");
        assert_eq!(cells("Mean lag"), ["—", "240 ms"]);
        assert_eq!(cells("At 1 tick"), ["—", "25 %"]);
        assert_eq!(cells("Mean"), ["—", "1.62 ms"]);
        assert_eq!(cells("95th percentile"), ["—", "—"]);
        assert_eq!(cells("Median peers"), ["—", "8.0"]);
        let rows = super::rows(&summary, &ids, &RELIABILITY);
        assert_eq!(rows[0].0, "Seen");
        assert_eq!(rows[0].1, ["—", "1,200"]);
        assert_eq!(rows[3].1[1], "86,390");
        assert_eq!(rows[6].1[1], "1 · 2 · 3");
        // Audit of M6: a Testnet miner's arrival is never timed, and its column says so.
        let miner = PerfNode {
            mines: true,
            ..node
        };
        summary.nodes.insert(id("zebrad-a"), miner);
        let rows = super::rows(&summary, &ids, &ARRIVAL);
        assert_eq!(rows[0].1, ["mines: arrival not compared", "1,198"]);
    }
}
