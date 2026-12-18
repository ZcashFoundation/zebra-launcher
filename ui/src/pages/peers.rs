//! The Peers page (docs/PEERS.md): the Running nodes on the selected node's network, the first
//! [`MAX_COMPARED`] in node order, compared. Chips pick the nodes, a toggle the set (connected
//! peers or address books), a state row the book's entries. While the page is on screen in a
//! visible window it asks for the report and the history every [`PEERS_EVERY`], which the
//! backend answers without asking a node; a chip change only projects the report
//! ([`launcher_types::peers::project`]).
//! The cards are in `peers/`: the map with its block list, Makeup, Churn, Overlap and Diversity.

mod blocks;
mod churn;
mod diversity;
mod makeup;
mod map;
mod overlap;

pub(crate) use map::cost_line;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use launcher_types::{
    Network, NodeId, NodeKind, Phase,
    map::GeoState,
    peers::{
        BookState, COLUMNS, MAX_COMPARED, NodePeers, PEERS_EVERY, PeerColumn, PeerGauges,
        PeerHistory, PeerSetKind, PeersQuery, PeersReport, SetSource,
    },
    status::StatusDoc,
};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api::{self, ApiResult},
    app::{AppState, Tab},
    charts::{
        Range,
        activity::{ColumnChart, Columns, Layer},
        widgets::RangeControl,
    },
    components::{icons::warning_icon, log_insights::local_hhmm},
    format::{local_datetime_short, relative},
    health::rpc_kind_text,
    node_state::NodeState,
    pages::dashboard::ask_while,
};

/// While a node's book is `Waiting`, its fetch takes seconds: the page asks again this soon,
/// [`RETRIES`] times at most for one query. It also asks this often while the map's GeoIP table
/// downloads or builds ([`PeersPage::busy`]).
const RETRY_EVERY: Duration = Duration::from_secs(5);
const RETRIES: u8 = 6;
/// The state row, in zebrad's words.
const STATES: [(Option<BookState>, &str); 7] = [
    (None, "All"),
    (Some(BookState::Live), "live"),
    (Some(BookState::Stale), "stale"),
    (Some(BookState::Pending), "connecting"),
    (Some(BookState::New), "never connected"),
    (Some(BookState::Failed), "failed"),
    (Some(BookState::Other), "unknown"),
];
const NO_NODE: &str = "Start a node to see its peers.";
const FIRST_SAMPLE: &str = "Reading peers: asked once a minute.";
const COLLECTING: &str = "Collecting: one point a minute.";
const AT_MOST: &str = "8 at most";

/// A Running node and its run, which has `getnodeaddresses` or not.
type Run = (NodeId, u64);
/// A chart layer's label, colour class, pattern class and whether it goes below zero.
type Style = (&'static str, &'static str, &'static str, bool);
/// The compared nodes, and their charts of the history ([`history_charts`]).
type Charts = (Signal<Vec<NodeState>>, Memo<Vec<Option<Columns>>>);
/// How a card draws its nodes' charts from their columns, each named by a function.
type Draw = fn(&[&[PeerColumn]], fn(SystemTime) -> String) -> Vec<Option<Columns>>;

/// The page apart from its view and timers, so a native test can drive it.
#[derive(Clone, Copy)]
struct PeersPage {
    /// The network's Running nodes, in node order.
    running: Memo<Vec<Run>>,
    /// The nodes whose chips are off.
    off: RwSignal<Vec<NodeId>>,
    set: RwSignal<PeerSetKind>,
    range: RwSignal<Range>,
    /// The report to ask for, and the history: nothing unless the page is on screen in a
    /// visible window and a node runs. The chips change neither, the set and its state only
    /// the report, the range only the history.
    wanted: Memo<Option<(PeersQuery, Vec<Run>)>>,
    wanted_history: Memo<Option<(Network, Range, Vec<Run>)>>,
    /// The wanted report while the held one's GeoIP table downloads or builds, so the map changes
    /// within seconds: it is asked for every [`RETRY_EVERY`] too.
    busy: Memo<Option<(PeersQuery, Vec<Run>)>>,
    /// The last report and the set it answered, which the cards label it by.
    report: RwSignal<Option<(PeerSetKind, PeersReport)>>,
    history: RwSignal<Option<PeerHistory>>,
    /// The wanted history that the one held was asked for: only it is followed with `since`.
    history_of: StoredValue<Option<(Network, Range, Vec<Run>)>>,
    /// The status document without its alerts, asked with the history: Churn's caption.
    status: RwSignal<Option<StatusDoc>>,
    /// The runs a book report found without `getnodeaddresses`.
    no_book: RwSignal<Vec<Run>>,
    /// The wanted query's number, which each new query counts up, and the quick asks made for
    /// it: those of an earlier query stop.
    quick: StoredValue<(u32, u8)>,
    /// The last ask for the report, for the history, for the map's block origins, and for the
    /// status document failed: only the first failure of a streak goes to the banner.
    failing: StoredValue<[bool; 4]>,
}

impl PeersPage {
    fn new(
        tab: RwSignal<Tab>,
        shown: RwSignal<bool>,
        network: Signal<Network>,
        nodes: Signal<Vec<NodeState>>,
    ) -> Self {
        let running = Memo::new(move |_| {
            let run = |node: &NodeState| {
                let status = node.status.read();
                (status.phase == Phase::Running).then(|| (node.id(), status.run))
            };
            nodes.with(|nodes| nodes.iter().filter_map(run).collect::<Vec<_>>())
        });
        let set = RwSignal::new(PeerSetKind::Connected);
        let range = RwSignal::new(Range::Hour4);
        let runs = move || {
            let runs = (tab.get() == Tab::Peers && shown.get()).then(|| running.get());
            runs.filter(|runs| !runs.is_empty())
        };
        let query = move || PeersQuery {
            network: network.get(),
            set: set.get(),
            map: true,
        };
        let wanted = Memo::new(move |_| Some((query(), runs()?)));
        let wanted_history = Memo::new(move |_| Some((network.get(), range.get(), runs()?)));
        let report = RwSignal::new(None::<(PeerSetKind, PeersReport)>);
        let busy = Memo::new(move |_| {
            let geo = |(_, report): &(_, PeersReport)| Some(report.map.as_ref()?.geo.clone());
            let geo = report.with(|report| report.as_ref().and_then(geo));
            let busy = matches!(geo, Some(GeoState::Fetching { .. } | GeoState::Building));
            wanted.get().filter(|_| busy)
        });
        PeersPage {
            running,
            off: RwSignal::new(Vec::new()),
            set,
            range,
            wanted,
            wanted_history,
            busy,
            report,
            history: RwSignal::new(None),
            history_of: StoredValue::new(None),
            status: RwSignal::new(None),
            no_book: RwSignal::new(Vec::new()),
            quick: StoredValue::new((0, 0)),
            failing: StoredValue::new([false; 4]),
        }
    }

    /// Asks for the wanted report with `call` and keeps it while still wanted, if `query` is
    /// still the wanted query's number. Returns when to ask again early ([`RETRY_EVERY`] while
    /// a book is `Waiting`) and the banner's text.
    async fn ask(
        self,
        query: u32,
        call: impl AsyncFnOnce(PeersQuery) -> ApiResult<PeersReport>,
    ) -> (Option<Duration>, Option<String>) {
        // An earlier query's quick ask, or one of a page that went (it is mounted only while
        // shown), asks nothing.
        let current = move || self.quick.try_with_value(|quick| quick.0) == Some(query);
        let wanted = self.wanted.try_get_untracked().flatten();
        let Some(wanted) = wanted.filter(|_| current()) else {
            return (None, None);
        };
        let report = match self.failed(0, call(wanted.0).await) {
            Ok(report) => report,
            Err(text) => return (None, text.map(|text| format!("Reading the peers: {text}"))),
        };
        if !current() || self.wanted.try_get_untracked().flatten() != Some(wanted.clone()) {
            return (None, None);
        }
        let book = wanted.0.set != PeerSetKind::Connected;
        let lacks = |(id, _): &&Run| {
            let mut nodes = report.nodes.iter();
            nodes.any(|node| node.node == *id && node.source == SetSource::NoBook)
        };
        if book {
            let lacking: Vec<Run> = wanted.1.iter().filter(lacks).cloned().collect();
            self.no_book.set(lacking);
        }
        // A failed fetch is not tried again before BOOK_EVERY, so only a book still to come is.
        let waiting = book && report.nodes.iter().any(waits);
        self.report.set(Some((wanted.0.set, report)));
        let quick = |(_, made): &mut (u32, u8)| (*made < RETRIES).then(|| *made += 1).is_some();
        let again = waiting && self.quick.try_update_value(quick) == Some(true);
        (again.then_some(RETRY_EVERY), None)
    }

    /// Asks for the wanted history with `call`, as [`PeersPage::ask`] does the report. When the
    /// history held was asked for the same wanted, it asks only for the columns since the newest
    /// row it holds and lays them over them ([`merge`]); otherwise, or when they do not line up,
    /// it asks for all of them.
    async fn ask_history(
        self,
        call: impl AsyncFn(Network, Option<u64>, Option<u64>) -> ApiResult<PeerHistory>,
    ) -> Option<String> {
        let wanted = self.wanted_history.try_get_untracked().flatten()?;
        let (network, range) = (wanted.0, wanted.1.span().map(|span| span.as_secs()));
        let follow = self.history_of.try_get_value().flatten() == Some(wanted.clone());
        let old = follow.then(|| self.history.try_get_untracked().flatten());
        let old = old.flatten();
        let since = old.as_ref().map(|old| old.at);
        let mut answer = (call(network, range, since).await).map(|new| merge(old, new, range));
        if let Ok(None) = answer {
            answer = call(network, range, None).await.map(Some);
        }
        let still = self.wanted_history.try_get_untracked().flatten() == Some(wanted.clone());
        match self.failed(1, answer) {
            Ok(history) if still => {
                self.history.set(history);
                self.history_of.set_value(Some(wanted));
                None
            }
            Ok(_) => None,
            Err(text) => text.map(|text| format!("Reading the peer history: {text}")),
        }
    }

    /// Notes whether the last ask for the report (`which` 0), the history (1), the block origins
    /// (2) or the status document (3) failed: the error's text for the first failure of a streak
    /// only.
    fn failed<T>(self, which: usize, result: ApiResult<T>) -> Result<T, Option<String>> {
        let was = |failing: &mut [bool; 4]| std::mem::replace(&mut failing[which], result.is_err());
        let was = self.failing.try_update_value(was);
        result.map_err(|error| (was == Some(false)).then(|| error.to_string()))
    }

    /// Asks for the report and for the history at once and every [`PEERS_EVERY`] while each is
    /// wanted, and for the report early while a book waits.
    fn ask_while_wanted(self, banner: RwSignal<Option<String>>) {
        let first = move |_: &_| {
            let next = |quick: &mut (u32, u8)| *quick = (quick.0.wrapping_add(1), 0);
            self.quick.update_value(next);
            self.ask_report(banner, self.quick.get_value().0);
        };
        let again = move |_: &_| self.ask_report(banner, self.quick.get_value().0);
        ask_while(self.wanted, PEERS_EVERY, first, again);
        ask_while(self.busy, RETRY_EVERY, |_| {}, again);
        let history = move |_: &_| {
            spawn_local(async move {
                if let Some(text) = self.ask_history(api::get_peer_history).await {
                    banner.set(Some(text));
                }
            });
        };
        ask_while(self.wanted_history, PEERS_EVERY, history, history);
        let status = move |_: &_| {
            spawn_local(async move {
                match self.failed(3, api::get_status_doc(false).await) {
                    Ok(doc) => drop(self.status.try_set(Some(doc))),
                    Err(Some(text)) => banner.set(Some(format!("Reading the status: {text}"))),
                    Err(None) => {}
                }
            });
        };
        ask_while(self.wanted_history, PEERS_EVERY, status, status);
    }

    /// The report's set of the node `id`, if it has one.
    fn peers(self, id: &NodeId) -> Option<NodePeers> {
        let report = self.report.read();
        let mut nodes = report.iter().flat_map(|(_, report)| &report.nodes);
        nodes.find(|node| node.node == *id).cloned()
    }

    /// Asks for the report of the query numbered `query`, and again early while it says to.
    fn ask_report(self, banner: RwSignal<Option<String>>, query: u32) {
        spawn_local(async move {
            let (again, text) = self.ask(query, api::get_peers).await;
            if text.is_some() {
                banner.set(text);
            }
            if let Some(delay) = again {
                set_timeout(move || self.ask_report(banner, query), delay);
            }
        });
    }
}

/// The chips of the `running` nodes, on or off, or `None` (greyed) past the first
/// [`MAX_COMPARED`]: by default the selected node and every other Running node on its network.
fn chips(running: &[NodeId], off: &[NodeId]) -> Vec<Option<bool>> {
    let chip = |(index, id): (usize, &NodeId)| (index < MAX_COMPARED).then(|| !off.contains(id));
    running.iter().enumerate().map(chip).collect()
}

/// The report's nodes whose chips are on, as a mask: its node `i` is bit `i`.
fn chosen(report: &PeersReport, off: &[NodeId]) -> u8 {
    let nodes = report.nodes.iter().take(MAX_COMPARED).enumerate();
    let on = nodes.filter(|(_, node)| !off.contains(&node.node));
    on.fold(0, |mask, (bit, _)| mask | 1 << bit)
}

/// Book's tooltip while it cannot be picked: a book report found every chosen run without
/// `getnodeaddresses`, and at least one run is chosen. A run not asked about yet may have it.
fn book_refused(running: &[Run], off: &[NodeId], no_book: &[Run]) -> Option<&'static str> {
    let chosen = (running.iter().take(MAX_COMPARED)).filter(|(id, _)| !off.contains(id));
    let mut chosen = chosen.peekable();
    let none = chosen.peek().is_some() && chosen.all(|run| no_book.contains(run));
    none.then_some("No chosen node has getnodeaddresses, so no address book can be listed")
}

/// The state row: none for connected peers, and "unknown" only while a full book has an entry
/// in a state Zeal does not know, or it is picked.
fn state_choices(
    set: PeerSetKind,
    report: Option<&PeersReport>,
) -> Vec<(Option<BookState>, &'static str)> {
    let PeerSetKind::Book { state } = set else {
        return Vec::new();
    };
    let other = |node: &NodePeers| node.book.is_some_and(|book| book.states[5] != [0, 0]);
    let unknown = state == Some(BookState::Other)
        || report.is_some_and(|report| report.nodes.iter().any(other));
    let shown =
        |(choice, _): &(Option<BookState>, &str)| unknown || *choice != Some(BookState::Other);
    STATES.into_iter().filter(shown).collect()
}

/// Whether the node waits for its first list, or its first book, with nothing failed: only then
/// can asking again soon bring one.
fn waits(peers: &NodePeers) -> bool {
    peers.source == SetSource::Waiting && peers.problem.is_none()
}

/// Whether the page shows [`FIRST_SAMPLE`]: before the first report, and while every node of
/// the report waits ([`waits`]).
fn first_sample(report: Option<&(PeerSetKind, PeersReport)>) -> bool {
    report.is_none_or(|(_, report)| report.nodes.iter().all(waits))
}

/// A node's set (§4.6): its source and age, or why it has none. `version` is its zebrad's.
fn source_text(
    name: &str,
    kind: NodeKind,
    version: &str,
    peers: &NodePeers,
    now: SystemTime,
) -> String {
    let ago = |at: u64| match UNIX_EPOCH.checked_add(Duration::from_secs(at)) {
        Some(time) => relative(time, now),
        None => String::new(),
    };
    let gossips = "showing the addresses it gossips";
    match peers.source {
        SetSource::Connected { at } => format!("{name}: connected peers, {}", ago(at)),
        SetSource::Book { at } => format!("{name}: address book, {}", ago(at)),
        SetSource::Gossiped { refused: true, .. } => {
            format!("{name} refuses verbose because its RPC has no authentication: {gossips}")
        }
        SetSource::Gossiped { .. } => format!("{name} ignores verbose: {gossips}"),
        SetSource::Waiting => match peers.problem {
            Some(kind) => format!("{name}: its peers cannot be read: {}", rpc_kind_text(kind)),
            None => format!("{name}: waiting for its first list"),
        },
        SetSource::NoBook if kind == NodeKind::Zakura => {
            format!("{name}: Zakura has no getnodeaddresses")
        }
        SetSource::NoBook => format!(
            "{name}: {} has no getnodeaddresses: its address book cannot be listed",
            format!("zebrad {version}").trim_end()
        ),
    }
}

/// The report's nodes in `mask`, with their bits.
fn compared_sets(report: &PeersReport, mask: u8) -> impl Iterator<Item = (usize, &NodePeers)> {
    let nodes = report.nodes.iter().take(MAX_COMPARED).enumerate();
    nodes.filter(move |(bit, _)| mask & 1 << bit != 0)
}

/// The node `id`'s name, as the node list has it.
fn name(id: &NodeId) -> String {
    let node = AppState::get().find(id);
    node.map_or_else(String::new, |node| node.info.with(|info| info.name.clone()))
}

/// The `held` history with `new` laid over it: from the column holding the `since` it was asked
/// with, its columns replace the held ones, and those that fell out of `range` back from its
/// `at`, or past the newest [`COLUMNS`], go. An answer without `since` replaces it all. `None`
/// when the two do not line up: other nodes, or columns of another width.
fn merge(held: Option<PeerHistory>, new: PeerHistory, range: Option<u64>) -> Option<PeerHistory> {
    let (Some(held), Some(since)) = (held, new.since) else {
        return Some(new);
    };
    let mut pairs = held.nodes.iter().zip(&new.nodes);
    let other = held.nodes.len() != new.nodes.len() || pairs.any(|(old, now)| old.0 != now.0);
    if other || held.width != new.width {
        return None;
    }
    let width = new.width.max(1);
    let start = range.map_or(0, |range| new.at.saturating_sub(range));
    let (from, start) = (since - since % width, start - start % width);
    let mut nodes = held.nodes;
    for ((_, columns), (_, added)) in nodes.iter_mut().zip(new.nodes) {
        columns.retain(|column| (start..from).contains(&column.t));
        columns.extend(added);
        columns.drain(..columns.len().saturating_sub(COLUMNS));
    }
    Some(PeerHistory { nodes, ..new })
}

/// The `nodes`' columns in `history`, none for a node it does not hold.
fn held<'a>(history: Option<&'a PeerHistory>, nodes: &[NodeState]) -> Vec<&'a [PeerColumn]> {
    let all = history.map_or(&[][..], |history| &history.nodes);
    let find = |node: &NodeState| all.iter().find(|(id, _)| *id == node.id());
    let columns = |node| find(node).map_or(&[][..], |(_, columns)| columns.as_slice());
    nodes.iter().map(columns).collect()
}

/// The node's address-book gauges, from its latest metrics.
fn gauges(node: NodeState) -> Option<PeerGauges> {
    node.metrics.with(|metrics| metrics.as_ref()?.peers)
}

/// `secs` after the Unix epoch, or the epoch past what a `SystemTime` holds.
fn unix(secs: u64) -> SystemTime {
    let time = UNIX_EPOCH.checked_add(Duration::from_secs(secs));
    time.unwrap_or(UNIX_EPOCH)
}

/// Each of `nodes`' columns as a chart's, named by `name` (`HH:MM` on the page), with a layer
/// per style whose values `values` takes from a column (`None`: not known), all on one scale
/// ([`share`]). A node with fewer than 2 columns has `None`: [`COLLECTING`].
fn charts<const N: usize>(
    nodes: &[&[PeerColumn]],
    styles: [Style; N],
    values: impl Fn(&PeerColumn) -> Option<[u32; N]>,
    name: fn(SystemTime) -> String,
) -> Vec<Option<Columns>> {
    let data = |columns: &[PeerColumn]| {
        let known: Vec<Option<[u32; N]>> = columns.iter().map(&values).collect();
        let layer = |(n, &(label, fill, pattern, below)): (usize, &Style)| {
            let value = |known: &Option<[u32; N]>| known.map_or(0, |values| values[n]);
            let values = known.iter().map(value).collect();
            Layer {
                label,
                fill,
                pattern,
                below,
                values,
            }
        };
        Columns {
            names: columns.iter().map(|column| name(unix(column.t))).collect(),
            unknown: known.iter().map(Option::is_none).collect(),
            layers: styles.iter().enumerate().map(layer).collect(),
            reach: [0.0; 2],
        }
    };
    let chart = |columns: &&[PeerColumn]| (columns.len() >= 2).then(|| data(columns));
    let mut charts: Vec<_> = nodes.iter().map(chart).collect();
    share(&mut charts);
    charts
}

/// Puts `charts` on one scale: the tallest stacks of any of them, above and below zero.
fn share(charts: &mut [Option<Columns>]) {
    let mut reach = [0.0f64; 2];
    for data in charts.iter().flatten() {
        reach[0] = reach[0].max(data.tallest(false));
        reach[1] = reach[1].max(data.tallest(true));
    }
    for data in charts.iter_mut().flatten() {
        data.reach = reach;
    }
}

/// The `compared` nodes with their charts of the page's history, as `charts` draws them:
/// computed once for all of their [`chart`]s, which [`pick`] theirs. A column is named `HH:MM`,
/// and with its day when it is All's, 10 minutes wide or more, whose times of day can repeat.
fn history_charts(page: PeersPage, compared: Signal<Vec<NodeState>>, charts: Draw) -> Charts {
    let all = Memo::new(move |_| {
        let nodes = compared.get();
        page.history.with(|history| {
            let name = match history.as_ref().map(|history| history.width) {
                Some(600..) => local_datetime_short,
                _ => local_hhmm,
            };
            charts(&held(history.as_ref(), &nodes), name)
        })
    });
    (compared, all)
}

/// The compared node `id`'s chart in `all`, which holds each compared node's in their order,
/// once per `side` (Churn: inbound, then outbound), as a memo of its own.
fn pick((compared, all): Charts, id: NodeId, side: usize) -> Memo<Option<Columns>> {
    Memo::new(move |_| {
        let nodes = compared.get();
        let at = nodes.iter().position(|node| node.id() == id)?;
        all.with(|all| all.get(at + side * nodes.len())?.clone())
    })
}

/// A column chart titled `title` of `data`, or [`COLLECTING`] without it. Built once for a
/// node, it follows the node's data, so its table, its picked column and the focus stay as the
/// history comes in.
fn chart(data: Memo<Option<Columns>>, title: &'static str, empty: &'static str) -> impl IntoView {
    let columns = Memo::new(move |_| data.get().unwrap_or_default());
    let collecting = || view! { <p class="muted">{COLLECTING}</p> };
    view! {
        <Show when=move || data.with(Option::is_some) fallback=collecting>
            <ColumnChart data=columns title axis="Time" unknown="Not recorded" empty />
        </Show>
    }
}

#[component]
pub fn Peers() -> impl IntoView {
    let state = AppState::get();
    let network = Signal::derive(move || state.node().info.with(|info| info.network));
    let nodes = Signal::derive(move || state.nodes_on(network.get()));
    let page = PeersPage::new(state.tab, state.shown, network, nodes);
    page.ask_while_wanted(state.backend_error);
    let running = move || {
        let runs = page.running.get();
        runs.iter()
            .filter_map(|(id, _)| state.find(id))
            .collect::<Vec<_>>()
    };
    let chip_row = move || {
        let (nodes, off) = (running(), page.off.get());
        let ids: Vec<NodeId> = nodes.iter().map(NodeState::id).collect();
        let chip = move |(node, on): (NodeState, Option<bool>)| {
            let id = node.id();
            let kind = page
                .peers(&id)
                .and_then(|peers| peers.problem)
                .map(rpc_kind_text);
            let failing = kind.map(|kind| format!("its peers cannot be read: {kind}"));
            let title = on.map_or(Some(AT_MOST.to_owned()), |_| failing.clone());
            let toggle = move |_| {
                page.off
                    .update(|off| match off.iter().position(|other| *other == id) {
                        Some(at) => drop(off.remove(at)),
                        None => off.push(id.clone()),
                    })
            };
            view! {
                <button type="button" class="peers-chip" aria-pressed=(on == Some(true)).to_string()
                    disabled=on.is_none() title=title on:click=toggle>
                    {failing.map(|text| view! { {warning_icon()} <span class="visually-hidden">{text}</span> })}
                    {node.info.with(|info| info.name.clone())}
                </button>
            }
        };
        let chips = nodes.into_iter().zip(chips(&ids, &off)).map(chip);
        (
            chips.collect_view(),
            (ids.len() > MAX_COMPARED).then_some(AT_MOST),
        )
    };
    let refused = move || {
        let (runs, off, no_book) = (page.running.read(), page.off.read(), page.no_book.read());
        book_refused(&runs, &off, &no_book)
    };
    let pick = move |set: PeerSetKind| {
        move |_| {
            if set == PeerSetKind::Connected || refused().is_none() {
                page.set.set(set);
            }
        }
    };
    let checked = move |set: PeerSetKind| move || (page.set.get() == set).to_string();
    let books = move || page.set.get() != PeerSetKind::Connected;
    let state_row = move || {
        let set = page.set.get();
        let choices = page
            .report
            .with(|report| state_choices(set, report.as_ref().map(|held| &held.1)));
        let choice = move |(state, label): (Option<BookState>, &'static str)| {
            let set = PeerSetKind::Book { state };
            view! { <button type="button" role="radio" aria-checked=checked(set) on:click=pick(set)>{label}</button> }
        };
        let row = choices.into_iter().map(choice).collect_view();
        books().then(|| view! { <div class="dash-segmented" role="radiogroup" aria-label="Book entries">{row}</div> })
    };
    let notes = move || {
        let now = state.now.get();
        let mut notes = Vec::new();
        for node in running() {
            let (name, kind) = node.info.with(|info| (info.name.clone(), info.kind));
            let stats = node.stats.read();
            let version = stats.as_ref().map_or("", |stats| &stats.zebrad_version);
            let set = page.peers(&node.id());
            let note = set.map(|peers| source_text(&name, kind, version, &peers, now));
            notes.extend(note.map(|note| view! { <li>{note}</li> }));
        }
        notes
    };
    let first = move || page.report.with(|report| first_sample(report.as_ref()));
    // The nodes whose chips are on, of the first MAX_COMPARED.
    let compared = Signal::derive(move || {
        let off = page.off.get();
        let first = running().into_iter().take(MAX_COMPARED);
        first.filter(|node| !off.contains(&node.id())).collect()
    });
    view! {
        <style>{crate::PEERS_CSS}</style>
        <div class="peers">
            <Show when=move || !page.running.read().is_empty() fallback=|| view! { <p class="muted">{NO_NODE}</p> }>
                <div class="peers-controls">
                    <div class="peers-chips" role="group" aria-label="Nodes compared">{chip_row}</div>
                    <div class="dash-segmented" role="radiogroup" aria-label="Peer set">
                        <button type="button" role="radio" aria-checked=checked(PeerSetKind::Connected)
                            on:click=pick(PeerSetKind::Connected)>"Connected"</button>
                        <button type="button" role="radio" aria-checked=move || books().to_string()
                            aria-disabled=move || refused().is_some().to_string() title=refused
                            on:click=pick(PeerSetKind::Book { state: None })>"Address book"</button>
                    </div>
                    {state_row}
                    <RangeControl value=page.range />
                </div>
                {move || first().then(|| view! { <p class="muted">{FIRST_SAMPLE}</p> })}
                <ul class="peers-sources">{notes}</ul>
                <map::MapCard page network banner=state.backend_error />
                <makeup::Makeup page compared />
                <churn::Churn page compared />
                <overlap::Overlap page network />
                <diversity::Diversity page />
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use launcher_types::{
        NodeInfo, RpcProblemKind, Status,
        peers::{BookCounts, project},
    };

    use super::*;
    use crate::api::ApiError;

    fn id(text: &str) -> NodeId {
        NodeId::new(text).expect("the tests name their nodes with lowercase slugs")
    }

    fn running_node(name: &str, run: u64) -> NodeState {
        let info = NodeInfo {
            id: id(name),
            name: name.to_owned(),
            ..crate::node_state::placeholder()
        };
        let node = NodeState::new_at(info, UNIX_EPOCH);
        let status = Status {
            phase: Phase::Running,
            run,
            ..Status::default()
        };
        node.record_status_at(status, UNIX_EPOCH);
        node
    }

    fn node_peers(name: &str, source: SetSource) -> NodePeers {
        NodePeers {
            node: id(name),
            source,
            dropped: 0,
            truncated: false,
            counts: Default::default(),
            connected: None,
            book: None,
            problem: None,
        }
    }

    fn report(nodes: Vec<NodePeers>, masks: Vec<(u8, u32)>) -> PeersReport {
        PeersReport {
            at: 100,
            nodes,
            masks,
            ..PeersReport::default()
        }
    }

    /// A page on Mainnet over `nodes`, with its tab and window signals.
    fn page(nodes: Vec<NodeState>) -> (PeersPage, RwSignal<Tab>, RwSignal<bool>) {
        let (tab, shown) = (RwSignal::new(Tab::Peers), RwSignal::new(true));
        let network = Signal::stored(Network::Mainnet);
        let page = PeersPage::new(tab, shown, network, Signal::stored(nodes));
        (page, tab, shown)
    }

    /// Runs `ask`, whose fake call answers at once.
    fn ready<T>(ask: impl Future<Output = T>) -> T {
        match pin!(ask).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("the fake call answers at once"),
        }
    }

    #[test]
    fn the_first_8_running_nodes_are_chosen_and_the_rest_greyed() {
        let ids: Vec<NodeId> = (0..10).map(|n| id(&format!("node-{n}"))).collect();
        let on = [vec![Some(true); 8], vec![None; 2]].concat();
        assert_eq!(chips(&ids, &[]), on, "by default every comparable node");
        let off = [ids[1].clone(), ids[9].clone()];
        let states = chips(&ids, &off);
        assert_eq!(
            (states[0], states[1], states[9]),
            (Some(true), Some(false), None)
        );
        assert!(AT_MOST.starts_with(&MAX_COMPARED.to_string()));
    }

    /// §4.6: the page asks only while it is on screen in a visible window and a node runs; the
    /// chips do not change what it asks, so a chip change projects the report it holds. A set
    /// or state change asks for the report alone, a range change for the history alone.
    #[test]
    fn asks_wait_for_the_tab_and_the_window_and_a_chip_change_asks_nothing() {
        Owner::new().with(|| {
            let (a, b) = (running_node("zebra-a", 1), running_node("zebra-b", 1));
            let (page, tab, shown) = page(vec![a, b]);
            let asks = || {
                (
                    page.wanted.get_untracked(),
                    page.wanted_history.get_untracked(),
                )
            };
            let asked = asks();
            let (set, range) = (asked.0.as_ref().map(|wanted| wanted.0.set), &asked.1);
            assert_eq!(set, Some(PeerSetKind::Connected));
            assert!(
                asked.0.as_ref().is_some_and(|wanted| wanted.0.map),
                "with the map card's"
            );
            assert_eq!(range.as_ref().map(|wanted| wanted.1), Some(Range::Hour4));
            tab.set(Tab::Dashboard);
            assert_eq!(asks(), (None, None), "another tab");
            tab.set(Tab::Peers);
            shown.set(false);
            assert_eq!(asks(), (None, None), "a hidden window");
            shown.set(true);

            let held = report(
                vec![
                    node_peers("zebra-a", SetSource::Waiting),
                    node_peers("zebra-b", SetSource::Waiting),
                ],
                vec![(0b01, 3), (0b11, 2), (0b10, 4)],
            );
            assert_eq!(chosen(&held, &[]), 0b11);
            page.off.set(vec![id("zebra-b")]);
            assert_eq!(asks(), asked, "nothing asked");
            assert_eq!(chosen(&held, &page.off.get_untracked()), 0b01);
            assert_eq!(project(&held.masks, 0b01), [(0b01, 5)]);

            page.set.set(PeerSetKind::Book { state: None });
            let book = asks();
            assert!(book.0 != asked.0 && book.1 == asked.1, "the report alone");
            page.range.set(Range::Hour1);
            let hour = asks();
            assert!(hour.0 == book.0 && hour.1 != book.1, "the history alone");
            b.record_status_at(Status::default(), UNIX_EPOCH);
            a.record_status_at(Status::default(), UNIX_EPOCH);
            assert_eq!(asks(), (None, None), "no node runs");
        });
    }

    /// §4.6: after a book report with a node still `Waiting`, the page asks again in 5 s, 6
    /// times at most for one query; a connected report or a listed book is not asked early, and
    /// a new query stops the quick asks of the one before.
    #[test]
    fn a_waiting_book_is_asked_again_6_times_5_s_apart() {
        Owner::new().with(|| {
            let (page, ..) = page(vec![running_node("zebra-a", 1)]);
            let answer = |source| Ok(report(vec![node_peers("zebra-a", source)], vec![]));
            let ask = |query, source| ready(page.ask(query, async |_| answer(source)));
            assert_eq!(ask(0, SetSource::Waiting), (None, None), "connected peers");
            page.set.set(PeerSetKind::Book { state: None });
            for _ in 0..6 {
                assert_eq!(ask(0, SetSource::Waiting), (Some(RETRY_EVERY), None));
            }
            assert_eq!(ask(0, SetSource::Waiting), (None, None), "6 at most");
            page.quick.set_value((1, 0));
            let asked = Cell::new(false);
            let stale = ready(page.ask(0, async |_| {
                asked.set(true);
                answer(SetSource::Waiting)
            }));
            assert_eq!((stale, asked.get()), ((None, None), false), "query 0's");
            assert_eq!(page.quick.get_value(), (1, 0), "query 1 keeps its 6");
            assert_eq!(ask(1, SetSource::Book { at: 90 }), (None, None), "listed");
            let mut failed = node_peers("zebra-a", SetSource::Waiting);
            failed.problem = Some(RpcProblemKind::TooLarge);
            let failed = Ok(report(vec![failed], vec![]));
            let asked = ready(page.ask(1, async |_| failed));
            assert_eq!(asked, (None, None), "fetched again only after BOOK_EVERY");
            assert_eq!(RETRY_EVERY, Duration::from_secs(5));

            let fail = |text: &str| ready(page.ask(1, async |_| Err(ApiError(text.into()))));
            assert_eq!(
                fail("refused").1.as_deref(),
                Some("Reading the peers: refused")
            );
            assert_eq!(fail("refused"), (None, None), "the same streak");
            // A state picked since, whose ask failed, does not label the report held.
            page.set.set(PeerSetKind::Book {
                state: Some(BookState::Live),
            });
            assert_eq!(fail("refused"), (None, None));
            let held = page.report.get_untracked().map(|(set, _)| set);
            let all = Some(PeerSetKind::Book { state: None });
            assert_eq!(held, all, "the last report stays, with the set it answered");
        });
    }

    /// Each kind of ask has a failure streak of its own, the map's block origins (`which` 2), asked
    /// every 10 s, among them: only the first failure after a success goes to the banner.
    #[test]
    fn only_the_first_failure_of_a_streak_goes_to_the_banner() {
        Owner::new().with(|| {
            let (page, ..) = page(vec![running_node("zebra-a", 1)]);
            let fail = |which| page.failed::<()>(which, Err(ApiError("refused".into())));
            let first = Err(Some("refused".to_owned()));
            assert_eq!(fail(2), first);
            assert_eq!(fail(2), Err(None), "the same streak");
            assert_eq!(fail(0), first, "the report's streak is its own");
            assert_eq!(page.failed(2, Ok(())), Ok(()));
            assert_eq!(fail(2), first, "a new streak");
        });
    }

    /// While the held report's GeoIP table downloads or builds, the page also asks for the wanted
    /// report every 5 s: not before a report or a download, once the table is ready or failed, nor
    /// while the tab or the window is hidden.
    #[test]
    fn a_map_whose_table_downloads_or_builds_is_asked_for_every_5_s() {
        Owner::new().with(|| {
            let (page, tab, shown) = page(vec![running_node("zebra-a", 1)]);
            let hold = |geo| {
                let map = launcher_types::map::MapLayer {
                    geo,
                    month: None,
                    peers: Vec::new(),
                    unplaced: 0,
                    trimmed: 0,
                    crawl: None,
                };
                let report = PeersReport {
                    map: Some(map),
                    ..PeersReport::default()
                };
                page.report.set(Some((PeerSetKind::Connected, report)));
                page.busy.get_untracked()
            };
            let wanted = page.wanted.get_untracked();
            assert!(wanted.is_some());
            assert_eq!(page.busy.get_untracked(), None, "no report yet");
            let fetching = GeoState::Fetching {
                done: 1,
                total: None,
            };
            assert_eq!(hold(fetching), wanted);
            assert_eq!(hold(GeoState::Building), wanted);
            assert_eq!(hold(GeoState::Absent), None);
            assert_eq!(hold(GeoState::Ready { newer: true }), None);
            let failed = GeoState::Failed {
                kind: launcher_types::map::GeoFail::Network,
            };
            assert_eq!(hold(failed), None);
            assert_eq!(hold(GeoState::Building), wanted);
            tab.set(Tab::Dashboard);
            assert_eq!(page.busy.get_untracked(), None, "another tab");
            tab.set(Tab::Peers);
            shown.set(false);
            assert_eq!(page.busy.get_untracked(), None, "a hidden window");
            shown.set(true);
            assert_eq!(page.busy.get_untracked(), wanted);
            assert_eq!(RETRY_EVERY, Duration::from_secs(5));
        });
    }

    /// Book is refused only once a book report found every chosen node's run without
    /// `getnodeaddresses`; a restarted run may have it.
    #[test]
    fn book_is_refused_when_no_chosen_run_has_the_rpc() {
        Owner::new().with(|| {
            let (page, ..) = page(vec![
                running_node("zebra-a", 1),
                running_node("zakura-b", 4),
            ]);
            let refused = || {
                let (runs, off) = (page.running.get_untracked(), page.off.get_untracked());
                book_refused(&runs, &off, &page.no_book.get_untracked())
            };
            assert_eq!(refused(), None, "not asked yet");
            page.set.set(PeerSetKind::Book { state: None });
            let found = report(
                vec![
                    node_peers(
                        "zebra-a",
                        SetSource::Gossiped {
                            at: 90,
                            refused: false,
                        },
                    ),
                    node_peers("zakura-b", SetSource::NoBook),
                ],
                vec![],
            );
            ready(page.ask(0, async |_| Ok(found)));
            assert_eq!(page.no_book.get_untracked(), [(id("zakura-b"), 4)]);
            assert_eq!(refused(), None, "zebra-a has it");
            page.off.set(vec![id("zebra-a")]);
            assert!(
                refused()
                    .unwrap_or_default()
                    .starts_with("No chosen node has getnodeaddresses")
            );
            let restarted = [(id("zebra-a"), 1), (id("zakura-b"), 5)];
            assert_eq!(
                book_refused(&restarted, &[id("zebra-a")], &page.no_book.get_untracked()),
                None
            );
        });
    }

    /// With every chip off no chosen run was found without `getnodeaddresses`, so Book is not
    /// refused, whatever the book reports found.
    #[test]
    fn book_is_not_refused_while_no_chip_is_on() {
        let runs = [(id("zebra-a"), 1), (id("zakura-b"), 4)];
        let off = [id("zebra-a"), id("zakura-b")];
        assert_eq!(book_refused(&runs, &off, &[]), None, "not asked yet");
        assert_eq!(book_refused(&runs, &off, &[(id("zakura-b"), 4)]), None);
        assert_eq!(book_refused(&runs, &off, &runs), None);
    }

    /// §4.3: the history is asked for whole at first, then once a minute only since the newest
    /// row the page holds: those columns replace the held ones from the column holding it, and
    /// the columns that fell out of the range go. Columns of another width are asked for whole,
    /// and so is a range whose whole ask failed, though its columns have the same width.
    #[test]
    fn the_history_follows_since_and_is_asked_whole_when_it_does_not_line_up() {
        Owner::new().with(|| {
            let (page, ..) = page(vec![running_node("zebra-a", 1)]);
            page.range.set(Range::Min15);
            let column = |t| PeerColumn {
                t,
                book: Some([1, 0, 0, 0, 0]),
                churn: None,
            };
            let history = |at, since, width, ts: &[u64]| PeerHistory {
                at,
                since,
                width,
                nodes: vec![(id("zebra-a"), ts.iter().copied().map(column).collect())],
            };
            let (calls, answers) = (RefCell::new(Vec::new()), RefCell::new(VecDeque::new()));
            let ask = || {
                ready(page.ask_history(async |_, range, since| {
                    calls.borrow_mut().push((range, since));
                    let answer = answers.borrow_mut().pop_front();
                    answer.expect("an answer for each call")
                }))
            };
            let answer = |history| answers.borrow_mut().push_back(Ok(history));
            let held = || {
                let history = page.history.get_untracked().expect("a history");
                history.nodes[0]
                    .1
                    .iter()
                    .map(|column| column.t)
                    .collect::<Vec<_>>()
            };
            let whole: Vec<u64> = (1..=16).map(|minute| minute * 60).collect();
            answer(history(1_000, None, 60, &whole));
            assert_eq!(ask(), None);
            assert_eq!(held(), whole);
            // 1,100 s: the 15 min reach back to 200 s, so the columns from 180 s on stay, and
            // those from the one holding 1,000 s (960 s) are the answer's.
            let mut new = history(1_100, Some(1_000), 60, &[960, 1_020, 1_080]);
            new.nodes[0].1[0].book = Some([7, 0, 0, 0, 0]);
            answer(new);
            assert_eq!(ask(), None);
            let kept: Vec<u64> = (3..=18).map(|minute| minute * 60).collect();
            assert_eq!(held(), kept);
            let history_now = page.history.get_untracked().expect("a history");
            assert_eq!(
                history_now.nodes[0].1[13].book,
                Some([7, 0, 0, 0, 0]),
                "960 s replaced"
            );
            // 1 h has 60 s columns too, but the 15 min held are not followed: a failed whole
            // ask keeps them, and the next ask is whole again.
            page.range.set(Range::Hour1);
            answers
                .borrow_mut()
                .push_back(Err(ApiError("no answer".into())));
            assert!(ask().is_some_and(|text| text.ends_with("no answer")));
            assert_eq!(held(), kept);
            let hour: Vec<u64> = (0..20).map(|minute| minute * 60).collect();
            answer(history(1_200, None, 60, &hour));
            assert_eq!(ask(), None);
            assert_eq!(held(), hour);
            answer(history(1_300, Some(1_200), 120, &[960]));
            answer(history(1_300, None, 120, &[480, 600]));
            assert_eq!(ask(), None);
            assert_eq!(held(), [480, 600]);
            let (min15, hour) = (Some(900), Some(3_600));
            let asked = [
                (min15, None),
                (min15, Some(1_000)),
                (hour, None),
                (hour, None),
                (hour, Some(1_200)),
                (hour, None),
            ];
            assert_eq!(calls.take(), asked);
        });
    }

    /// A node's chart is built once and follows it by id, on either side, across a chip change
    /// that moves the other nodes' charts.
    #[test]
    fn a_nodes_chart_follows_it_by_id_across_a_chip_change() {
        Owner::new().with(|| {
            let nodes = [running_node("zebra-a", 1), running_node("zebra-b", 1)];
            let named = |name: &str| {
                let names = vec![name.to_owned()];
                Some(Columns {
                    names,
                    ..Columns::default()
                })
            };
            let compared = RwSignal::new(nodes.to_vec());
            let charts = ["a in", "b in", "a out", "b out"].map(named).to_vec();
            let charts = RwSignal::new(charts);
            let all: Charts = (compared.into(), Memo::new(move |_| charts.get()));
            let (a_in, b_out) = (pick(all, id("zebra-a"), 0), pick(all, id("zebra-b"), 1));
            let names = |data: Memo<Option<Columns>>| data.get_untracked().map(|data| data.names);
            assert_eq!(names(a_in), Some(vec!["a in".to_owned()]));
            assert_eq!(names(b_out), Some(vec!["b out".to_owned()]));
            compared.set(vec![nodes[1]]);
            charts.set(["b in", "b out"].map(named).to_vec());
            assert_eq!(names(b_out), Some(vec!["b out".to_owned()]));
            assert_eq!(names(a_in), None, "its chip is off");
        });
    }

    /// All's columns, 10 minutes wide or more, are named with their day, since their times of
    /// day can repeat. (`HH:MM` reads the browser's zone, which a native test has not.)
    #[test]
    fn alls_columns_are_named_with_their_day() {
        Owner::new().with(|| {
            let node = running_node("zebra-a", 1);
            let (page, ..) = page(vec![node]);
            let (day, column) = (86_400, |t| PeerColumn {
                t,
                book: None,
                churn: None,
            });
            page.history.set(Some(PeerHistory {
                at: 2 * day,
                since: None,
                width: 1_800,
                nodes: vec![(id("zebra-a"), vec![column(day / 2), column(day + day / 2)])],
            }));
            let names: Draw = |nodes, name| {
                let names =
                    |columns: &[PeerColumn]| columns.iter().map(|c| name(unix(c.t))).collect();
                let data = |columns: &&[PeerColumn]| Columns {
                    names: names(columns),
                    ..Columns::default()
                };
                nodes.iter().map(|columns| Some(data(columns))).collect()
            };
            let (_, all) = history_charts(page, Signal::stored(vec![node]), names);
            let names = all.get_untracked()[0].clone().map(|data| data.names);
            let want = ["1 Jan, 12:00", "2 Jan, 12:00"].map(str::to_owned).to_vec();
            assert_eq!(names, Some(want));
        });
    }

    #[test]
    fn the_state_row_shows_for_the_book_only_with_unknown_when_an_entry_has_it() {
        let labels = |set, report: Option<&PeersReport>| -> Vec<&str> {
            state_choices(set, report)
                .into_iter()
                .map(|(_, label)| label)
                .collect()
        };
        assert!(labels(PeerSetKind::Connected, None).is_empty());
        let all = PeerSetKind::Book { state: None };
        let known = [
            "All",
            "live",
            "stale",
            "connecting",
            "never connected",
            "failed",
        ];
        assert_eq!(labels(all, None), known);
        let mut node = node_peers("zebra-a", SetSource::Book { at: 90 });
        node.book = Some(BookCounts {
            at: 90,
            states: [[3, 1], [0, 0], [0, 0], [9, 0], [2, 2], [0, 0]],
        });
        assert_eq!(
            labels(all, Some(&report(vec![node.clone()], vec![]))),
            known
        );
        node.book = node.book.map(|book| BookCounts {
            states: [[0, 0], [0, 0], [0, 0], [0, 0], [0, 0], [0, 1]],
            ..book
        });
        let unknown = [known.as_slice(), &["unknown"]].concat();
        assert_eq!(labels(all, Some(&report(vec![node], vec![]))), unknown);
        let picked = PeerSetKind::Book {
            state: Some(BookState::Other),
        };
        assert_eq!(labels(picked, None), unknown, "still picked");
    }

    /// Every state of §4.6 says what it is.
    #[test]
    fn every_state_has_its_text() {
        assert_eq!(NO_NODE, "Start a node to see its peers.");
        assert_eq!(FIRST_SAMPLE, "Reading peers: asked once a minute.");
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let text = |kind, version, source| {
            source_text("Zebra", kind, version, &node_peers("zebra-a", source), now)
        };
        let zebrad = NodeKind::Zebrad;
        let texts = [
            (
                SetSource::Connected { at: 880 },
                "Zebra: connected peers, 2 min ago",
            ),
            (
                SetSource::Book { at: 700 },
                "Zebra: address book, 5 min ago",
            ),
            (SetSource::Waiting, "Zebra: waiting for its first list"),
            (
                SetSource::Gossiped {
                    at: 900,
                    refused: true,
                },
                "Zebra refuses verbose because its RPC has no authentication: showing the addresses it gossips",
            ),
            (
                SetSource::Gossiped {
                    at: 900,
                    refused: false,
                },
                "Zebra ignores verbose: showing the addresses it gossips",
            ),
            (
                SetSource::Connected { at: u64::MAX },
                "Zebra: connected peers, ",
            ),
        ];
        for (source, expected) in texts {
            assert_eq!(text(zebrad, "", source), expected);
        }
        assert_eq!(
            text(zebrad, "7.3.0", SetSource::NoBook),
            "Zebra: zebrad 7.3.0 has no getnodeaddresses: its address book cannot be listed"
        );
        assert_eq!(
            text(NodeKind::Zakura, "1.9.1", SetSource::NoBook),
            "Zebra: Zakura has no getnodeaddresses"
        );
        assert_eq!(COLLECTING, "Collecting: one point a minute.");

        // A node waits for its first list until one fails: the page then says what failed.
        let waiting = node_peers("zebra-a", SetSource::Waiting);
        let mut failed = waiting.clone();
        failed.problem = Some(RpcProblemKind::Timeout);
        assert_eq!(
            source_text("Zebra", zebrad, "", &failed, now),
            "Zebra: its peers cannot be read: no answer in time"
        );
        let book = PeerSetKind::Book { state: None };
        let all_wait = (book, report(vec![waiting.clone()], vec![]));
        assert!(first_sample(None) && first_sample(Some(&all_wait)));
        let one_failed = (book, report(vec![waiting, failed], vec![]));
        assert!(!first_sample(Some(&one_failed)));
    }
}
