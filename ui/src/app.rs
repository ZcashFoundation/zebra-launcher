//! The app shell: shared state, backend subscriptions, the header or the sidebar, the pages
//! and the first-run wizard.

use std::time::{Duration, SystemTime};

use launcher_types::{
    ApplyError, ApplyOutcome, LogLine, MAX_NODES, MachineResources, Network, NodeId, NodeInfo,
    NodeTick, Settings, Theme, Tick, UpdateHealthFailure, UpdateInfo, UpdateState, herd::HerdView,
};
use leptos::{
    ev,
    prelude::*,
    task::{spawn_local, spawn_local_scoped_with_cancellation},
};
use wasm_bindgen::JsCast;

use crate::{
    api, clock,
    components::{
        add_node::AddNode,
        herd_header::HerdHeader,
        nav::Nav,
        sidebar::Sidebar,
        stale_banner::StaleBanner,
        status_strip::StatusStrip,
        updates::{HealthFailureBanner, UpdateBanner},
    },
    health::{machine_history, memory_carrier},
    insights::{
        RunEvent,
        events::{
            config_failure_event, config_outcome_event, config_replaced_event, update_events,
        },
    },
    machine_history::MachineHistory,
    node_state::{self, NodeState, Snapshot},
    pages::{
        configure::Configure,
        dashboard::Dashboard,
        docs::{Docs, DocsSection},
        first_run::FirstRun,
        grafana::Grafana,
        logs::Logs,
        node_settings::NodeSettings,
        overview::Overview,
        settings::SettingsPage,
    },
    theme,
    update_text::update_needs_attention,
};

/// The pages: the six of the tab bar, and the overview and a node's settings of a launcher
/// that runs several nodes, which the sidebar and the node header show instead of the tab bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Dashboard,
    Logs,
    Grafana,
    Configure,
    Docs,
    NodeSettings,
    Settings,
}

/// A mark on a tab: something there wants a look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    /// There is something to see, without a number.
    Dot,
    /// How many new things there are.
    Count(u32),
}

impl Badge {
    /// The number shown in the badge, if any.
    pub fn text(self) -> Option<String> {
        match self {
            Badge::Dot => None,
            Badge::Count(count) => Some(count.to_string()),
        }
    }

    /// What the badge means, for assistive technology.
    pub fn label(self) -> String {
        match self {
            Badge::Dot => "needs attention".to_owned(),
            Badge::Count(1) => "1 new".to_owned(),
            Badge::Count(count) => format!("{count} new"),
        }
    }
}

impl Tab {
    pub const ALL: [Tab; 6] = [
        Tab::Dashboard,
        Tab::Logs,
        Tab::Grafana,
        Tab::Configure,
        Tab::Docs,
        Tab::Settings,
    ];

    /// The pages about the selected node, as opposed to the overview and the launcher's own.
    /// Node settings has a tab in the node header of several nodes only: with one node,
    /// Settings holds what it would.
    pub const NODE: [Tab; 5] = [
        Tab::Dashboard,
        Tab::Logs,
        Tab::Configure,
        Tab::Docs,
        Tab::NodeSettings,
    ];

    pub fn is_node_tab(self) -> bool {
        Tab::NODE.contains(&self)
    }

    pub fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Dashboard => "Dashboard",
            Tab::Logs => "Logs",
            Tab::Grafana => "Grafana",
            Tab::Configure => "Configure",
            Tab::Docs => "Docs",
            Tab::NodeSettings => "Node settings",
            Tab::Settings => "Settings",
        }
    }

    /// The tab's position, 1 to 6: its keyboard shortcut is Ctrl (or Cmd) plus this digit.
    pub fn number(self) -> usize {
        Tab::ALL.iter().position(|tab| *tab == self).unwrap_or(0) + 1
    }

    /// The tab `by` places to the right (to the left when negative), wrapping around the ends:
    /// the arrow keys in the tab bar.
    pub fn step(self, by: i32) -> Tab {
        let len = Tab::ALL.len() as i32;
        let index = (self.number() as i32 - 1 + by).rem_euclid(len);
        Tab::ALL[index as usize]
    }

    /// Whether the tab's page stays mounted while another page is on screen: the pages that
    /// hold an unsaved draft do, Configure (the config editor's draft), Node settings and
    /// Settings (their forms), so the draft survives a switch of tabs. Every other page exists
    /// only while it is shown, so a hidden one reads no signal and runs no clock, chart or
    /// frame (M3 §2.7).
    pub fn stays_mounted(self) -> bool {
        match self {
            Tab::Configure | Tab::NodeSettings | Tab::Settings => true,
            Tab::Overview | Tab::Dashboard | Tab::Logs | Tab::Grafana | Tab::Docs => false,
        }
    }

    /// Whether the tab's page is mounted while `shown` is the tab on screen
    /// ([`Tab::stays_mounted`]).
    pub fn mounted(self, shown: Tab) -> bool {
        self == shown || self.stays_mounted()
    }

    /// The tab's name in element ids.
    pub fn slug(self) -> &'static str {
        match self {
            Tab::Overview => "overview",
            Tab::Dashboard => "dashboard",
            Tab::Logs => "logs",
            Tab::Grafana => "grafana",
            Tab::Configure => "configure",
            Tab::Docs => "docs",
            Tab::NodeSettings => "node-settings",
            Tab::Settings => "settings",
        }
    }

    /// The id of the tab's button in the tab bar; its page names it in `aria-labelledby`.
    pub fn button_id(self) -> String {
        format!("tab-{}", self.slug())
    }

    /// The id of the tab's page; the button names it in `aria-controls`.
    pub fn page_id(self) -> String {
        format!("page-{}", self.slug())
    }

    /// The tab for a keyboard shortcut, from a keydown's `key` and `code`: `1` to `6`, or the
    /// layout-independent `Digit1` to `Digit6`. The caller checks the modifier.
    pub fn from_shortcut(key: &str, code: &str) -> Option<Tab> {
        let digit = if key.len() == 1 && key.bytes().all(|b| b.is_ascii_digit()) {
            key
        } else {
            code.strip_prefix("Digit")?
        };
        let number: usize = digit.parse().ok()?;
        Tab::ALL.get(number.checked_sub(1)?).copied()
    }

    /// The mark on the tab, if anything there wants a look.
    pub fn badge(self, state: &AppState) -> Option<Badge> {
        match self {
            Tab::Settings => state
                .update
                .with(|info| {
                    info.as_ref()
                        .is_some_and(|info| update_needs_attention(&info.state))
                })
                .then_some(Badge::Dot),
            // The problems that came while the Logs page was not shown
            // (`NodeState::unseen_problems`).
            Tab::Logs => {
                let unseen = state.node().unseen_problems();
                (unseen > 0).then_some(Badge::Count(unseen))
            }
            Tab::Overview
            | Tab::Dashboard
            | Tab::Grafana
            | Tab::Configure
            | Tab::Docs
            | Tab::NodeSettings => None,
        }
    }
}

/// State shared by every page, provided as context.
#[derive(Clone, Copy)]
pub struct AppState {
    pub tab: RwSignal<Tab>,
    /// The document section shown by the Docs tab and selected by its toolbar or a docs link.
    pub docs_section: RwSignal<DocsSection>,
    /// The nodes the backend runs, in its order: until its list arrives, a placeholder for the
    /// first ([`node_state::placeholder`]).
    pub nodes: RwSignal<Vec<NodeState>>,
    /// Whether the backend's node list has arrived.
    pub nodes_loaded: RwSignal<bool>,
    /// The launcher's own data folder (`FirstRunInfo::default_data_dir`), where the first
    /// node keeps its chain unless another folder was chosen; `None` until read.
    pub default_data_dir: RwSignal<Option<String>>,
    /// The node the node pages (Dashboard, Logs, Configure, Docs, Node settings) show and the
    /// node commands act on; read it with [`AppState::node`].
    pub selected: RwSignal<NodeState>,
    /// The network the shell shows when it runs several nodes: the sidebar, the overview and
    /// the node pages list only that network's nodes, and Testnet is marked everywhere.
    pub network: RwSignal<Network>,
    /// `None` until loaded.
    pub settings: RwSignal<Option<Settings>>,
    /// Whether the resolved appearance is dark (the setting, or the system preference when
    /// the setting follows it). Embedded pages pick their theme from it.
    pub resolved_dark: RwSignal<bool>,
    /// The appearance chosen in the Settings form while it differs from the stored one, so the
    /// choice shows at once; `None` otherwise. Set by the Settings page, read by `theme`.
    pub preview_theme: RwSignal<Option<Theme>>,
    /// Ticks every second, for countdowns and "5 s ago" texts; stands still while the page is
    /// hidden, and shown again until the tick it asks for lands ([`PageClock`]).
    pub now: RwSignal<SystemTime>,
    /// Whether the page is shown: `document.hidden` is false and Zeal has not hidden its window
    /// itself, so the window is neither minimized nor hidden to the tray ([`ShownReports`]).
    /// What the UI asks for on a timer it asks only then.
    pub shown: RwSignal<bool>,
    /// The last error from loading or subscribing, shown under the header.
    pub backend_error: RwSignal<Option<String>>,
    /// What the updater is doing, `None` until loaded.
    pub update: RwSignal<Option<UpdateInfo>>,
    /// An `update_health_failed` event. The same failure is usually in
    /// `update.health_failure` too; see [`AppState::health_failure`].
    pub update_health: RwSignal<Option<UpdateHealthFailure>>,
    /// A text filter another page asks the Logs page to apply (a problem picked on the
    /// dashboard). The Logs page takes it and clears it.
    pub log_filter_request: RwSignal<Option<String>>,
    /// The computer's CPU and memory, read every 5 s; `None` until the first reading, and on
    /// platforms the backend cannot read.
    pub machine: RwSignal<Option<MachineResources>>,
    /// The computer's samples since the launcher opened.
    pub machine_history: RwSignal<MachineHistory>,
    /// The node that carries the memory verdict, of either network ([`memory_carrier`]): one
    /// for the app, so every page agrees, and its previous value keeps the verdict on one of
    /// two nodes that use about as much memory.
    pub memory_carrier: Memo<Option<NodeId>>,
    /// Opens the add-node dialog: the sidebar, the overview and Settings → Nodes.
    pub add_node: Callback<()>,
    /// Each network's herd, as its latest `herd` event or the snapshot gave it.
    pub herds: RwSignal<Vec<HerdView>>,
}

impl AppState {
    pub fn get() -> Self {
        expect_context()
    }

    /// Opens the selected node's offline documentation at `section`.
    pub fn open_docs(&self, section: DocsSection) {
        self.docs_section.set(section);
        self.tab.set(Tab::Docs);
    }

    fn report(&self, what: &str, result: api::ApiResult<()>) {
        if let Err(error) = result {
            self.backend_error.set(Some(format!("{what}: {error}")));
        }
    }

    /// A callback for payloads that do not deserialize: shows the message under the header.
    fn payload_error(self) -> impl Fn(String) + 'static {
        move |message| self.backend_error.set(Some(message))
    }

    /// The node the node pages show, tracked: a page that reads it follows a change of the
    /// selected node.
    pub fn node(&self) -> NodeState {
        self.selected.get()
    }

    /// The node with `id`, untracked ([`event_target`]).
    pub fn find(&self, id: &NodeId) -> Option<NodeState> {
        let loaded = self.nodes_loaded.get_untracked();
        self.nodes.with_untracked(|nodes| {
            event_target(loaded, nodes.iter().map(NodeState::id), id).map(|index| nodes[index])
        })
    }

    /// Whether the backend runs several nodes, tracked: the sidebar then replaces the tab bar.
    pub fn herd(&self) -> bool {
        self.nodes.with(|nodes| nodes.len() > 1)
    }

    /// Why no node can be added now, tracked: at most [`MAX_NODES`].
    pub fn add_refused(&self) -> Option<String> {
        (self.nodes.with(Vec::len) >= MAX_NODES)
            .then(|| format!("Zeal runs at most {MAX_NODES} nodes."))
    }

    /// The first node, tracked: the one the first run sets up.
    pub fn first_node(&self) -> NodeState {
        self.nodes.with(|nodes| nodes[0])
    }

    /// The nodes on `network`, in the backend's order, tracked.
    pub fn nodes_on(&self, network: Network) -> Vec<NodeState> {
        self.nodes.with(|nodes| {
            nodes
                .iter()
                .copied()
                .filter(|node| node.info.with(|info| info.network) == network)
                .collect()
        })
    }

    /// The nodes on the network the shell shows ([`AppState::network`]), tracked.
    pub fn scoped_nodes(&self) -> Vec<NodeState> {
        self.nodes_on(self.network.get())
    }

    /// `network`'s herd, tracked: `None` until its view arrived.
    pub fn herd_of(&self, network: Network) -> Option<HerdView> {
        self.herds
            .with(|views| views.iter().find(|view| view.network == network).cloned())
    }

    /// Publishes a sample of the computer and keeps it in the history.
    fn record_machine(&self, machine: Option<MachineResources>) {
        if let Some(machine) = &machine {
            self.machine_history.update(|history| history.push(machine));
        }
        self.machine.set(machine);
    }

    /// Applies a tick: each node's values go to the node with its id ([`apply_node_ticks`]),
    /// the computer's to [`AppState::machine`]. Zeal's own row is not shown yet.
    fn apply_tick(&self, tick: Tick) {
        let loaded = self.nodes_loaded.get_untracked();
        // A copy of the list, so recording holds no borrow of it.
        let nodes = self.nodes.get_untracked();
        apply_node_ticks(loaded, &nodes, tick.nodes);
        if let Some(machine) = tick.machine {
            self.record_machine(machine);
        }
    }

    /// Keeps a network's newest herd.
    fn record_herd(&self, view: HerdView) {
        self.herds.update(|views| {
            match views.iter_mut().find(|known| known.network == view.network) {
                Some(known) => *known = view,
                None => views.push(view),
            }
        });
    }

    /// [`AppState::node`] without tracking, for event handlers and the shell's own steps.
    pub fn node_untracked(&self) -> NodeState {
        self.selected.get_untracked()
    }

    /// Keeps an event that concerns every node (a launcher update stops and restarts them
    /// all) on each node's timeline.
    fn record_event_everywhere(&self, event: RunEvent) {
        self.nodes.with_untracked(|nodes| {
            for node in nodes {
                node.record_event(event.clone());
            }
        });
    }

    /// Publishes what the updater reports, turning its steps into session events
    /// ([`update_events`]).
    fn record_update(&self, info: UpdateInfo) {
        let now = clock::now();
        self.update.with_untracked(|previous| {
            for event in update_events(previous.as_ref(), &info, now) {
                self.record_event_everywhere(event);
            }
        });
        self.update.set(Some(info));
    }

    /// An `update_state` event: the loaded info moves along; before the info is loaded the
    /// state alone is not shown, since the info that follows carries it too.
    fn record_update_state(&self, update_state: UpdateState) {
        let info = self.update.with_untracked(|info| {
            info.as_ref().map(|info| UpdateInfo {
                state: update_state,
                ..info.clone()
            })
        });
        if let Some(info) = info {
            self.record_update(info);
        }
    }

    /// The Configure page saved `node`'s config: the outcome joins its timeline
    /// ("Configuration applied", or rolled back when zebrad rejected it).
    pub fn record_config_outcome(&self, node: NodeState, outcome: &ApplyOutcome) {
        node.record_event(config_outcome_event(outcome, clock::now()));
    }

    /// A save of `node`'s config failed where the Configure page did not show it (another node
    /// was shown when the failure arrived): the failure joins its timeline instead, so it is
    /// not lost.
    pub fn record_config_failure(&self, node: NodeState, error: &ApplyError) {
        node.record_event(config_failure_event(error, clock::now()));
    }

    /// Brings the node list in line with the backend's `list`. A node keeps its state (its
    /// histories, log and analysis) by id; a node whose id the first run changed keeps it by
    /// its place in the list; a new node gets a fresh state, its snapshots and its log; a node
    /// that left the list leaves, and its state is disposed of ([`NodeState::dispose`]). The
    /// first list fills the placeholder. It may run under any owner, a Leptos `on:` handler's
    /// view's included: a new node's owner is a root of its own ([`NodeState::new_at`]), which
    /// no view's cleanup takes along.
    pub fn apply_nodes(self, list: Vec<NodeInfo>) {
        self.apply_nodes_at(list, clock::now(), fetch_snapshots);
    }

    /// [`AppState::apply_nodes`] with a new node's state started at `now`, and its snapshots
    /// read by `fetch`: a native test has neither JavaScript's clock nor the backend.
    fn apply_nodes_at(
        self,
        list: Vec<NodeInfo>,
        now: SystemTime,
        fetch: impl Fn(AppState, NodeState),
    ) {
        if list.is_empty() {
            return;
        }
        let current = self.nodes.get_untracked();
        let first_load = !self.nodes_loaded.get_untracked();
        let current_ids: Vec<NodeId> = current.iter().map(NodeState::id).collect();
        let ids: Vec<NodeId> = list.iter().map(|info| info.id.clone()).collect();
        let plan = reuse_plan(&current_ids, &ids, first_load);
        let mut next: Vec<NodeState> = Vec::with_capacity(list.len());
        let mut kept = vec![false; current.len()];
        for (info, reuse) in list.into_iter().zip(plan) {
            match reuse {
                Some(index) => {
                    kept[index] = true;
                    let node = current[index];
                    if node.info.with_untracked(|known| *known != info) {
                        node.info.set(info);
                    }
                    // The placeholder had no subscriptions yet.
                    if first_load && index == 0 {
                        subscribe_node(self, node, &fetch);
                    }
                    next.push(node);
                }
                None => {
                    let node = NodeState::new_at(info, now);
                    subscribe_node(self, node, &fetch);
                    next.push(node);
                }
            }
        }
        let several = next.len() > 1;
        let selected = self.selected.get_untracked();
        self.nodes.set(next.clone());
        self.nodes_loaded.set(true);
        if !next.contains(&selected) {
            let networks: Vec<Network> = next
                .iter()
                .map(|node| node.info.with_untracked(|info| info.network))
                .collect();
            let index = pick_in_scope(None, &networks, self.network.get_untracked()).unwrap_or(0);
            self.selected.set(next[index]);
            if several && self.tab.get_untracked().is_node_tab() {
                self.tab.set(Tab::Overview);
            }
        }
        // Several nodes open on the overview; one node opens on its dashboard, as before.
        if first_load && several && self.tab.get_untracked() == Tab::Dashboard {
            self.tab.set(Tab::Overview);
        }
        // A node that left the list goes with its state (seeds 27 and 31), last: the list, the
        // selection and the tab no longer name it, so the views that showed it run again before
        // the views inside them that read it (Leptos runs an outer view first, and the inner
        // ones go with it), and none reads it again.
        for (node, kept) in current.into_iter().zip(kept) {
            if !kept {
                node.dispose();
            }
        }
    }

    /// `node`'s data folder as the pages name it: `None` for the launcher's own data folder,
    /// tracked.
    pub fn chosen_data_dir(&self, node: NodeState) -> Option<String> {
        let dir = node.info.with(|info| info.data_dir.clone());
        let default = self.default_data_dir.get();
        (default.as_deref() != Some(dir.as_str())).then_some(dir)
    }

    /// Reads the node list again, after a change this window made.
    pub fn refresh_nodes(self) {
        spawn_local(async move {
            match api::list_nodes().await {
                Ok(list) => self.apply_nodes(list),
                Err(error) => self.report("Reading the nodes", Err(error)),
            }
        });
    }

    /// Folds a batch of `node`'s log lines into its state; problems in it count as seen when
    /// its Logs page is the one shown. A gap marker in it asks `log_history` for the lines it
    /// stands for, which take their places in the node's log as they come (seed 30). A batch
    /// that lands once the node left the list (sent before its subscription ended) is dropped,
    /// and so is the answer to a gap's read.
    fn record_logs(&self, node: NodeState, batch: Vec<LogLine>) {
        self.record_logs_at(node, batch, clock::now());
    }

    /// [`AppState::record_logs`] at `now`, for native tests.
    fn record_logs_at(&self, node: NodeState, batch: Vec<LogLine>, now: SystemTime) {
        if node.is_disposed() {
            return;
        }
        let on_logs_page = self.tab.get_untracked() == Tab::Logs && self.node_untracked() == node;
        if let Some(since) = node.record_logs_at(batch, on_logs_page, now) {
            let state = *self;
            let id = node.id();
            spawn_local(async move {
                let result = api::log_history(&id, since).await;
                if node.is_disposed() {
                    return;
                }
                match result {
                    Ok(lines) => node.fill_gap(lines),
                    Err(error) => {
                        state.report("Reading the log lines a gap stands for", Err(error))
                    }
                }
            });
        }
    }

    /// The post-update health failure, from the event or the update info.
    pub fn health_failure(&self) -> Option<UpdateHealthFailure> {
        self.update_health.get().or_else(|| {
            self.update
                .with(|info| info.as_ref().and_then(|info| info.health_failure.clone()))
        })
    }
}

/// Which of the nodes with `ids` is the one with `id`: none before the backend's list arrived
/// (`loaded`). Until then the only node is the placeholder, whose id is a guess
/// (`zebrad-mainnet`) that another node may carry; the first list hands the placeholder to
/// the first node whatever its id, so an event kept in it would show under another node. A
/// node's snapshots are read after the list, so what is dropped here is covered.
fn event_target(loaded: bool, mut ids: impl Iterator<Item = NodeId>, id: &NodeId) -> Option<usize> {
    if !loaded {
        return None;
    }
    ids.position(|known| known == *id)
}

/// Hands each node's part of a tick to the node with its id among `nodes`; one for a node the
/// list has not brought, yet (`loaded` is false) or any more, is dropped ([`event_target`]).
fn apply_node_ticks(loaded: bool, nodes: &[NodeState], ticks: Vec<NodeTick>) {
    for tick in ticks {
        if let Some(index) = event_target(loaded, nodes.iter().map(NodeState::id), &tick.id) {
            nodes[index].apply_tick(tick);
        }
    }
}

/// For each node of the backend's list (`new`, its ids in order), the index in `current` of
/// the state it keeps: the one with its id, or, for a node whose id the first run changed, the
/// one in its place whose id left the list (on the first list, the placeholder in the first
/// place). `None`: a fresh state.
pub fn reuse_plan(current: &[NodeId], new: &[NodeId], first_load: bool) -> Vec<Option<usize>> {
    let mut used = vec![false; current.len()];
    new.iter()
        .enumerate()
        .map(|(index, id)| {
            let by_id = current.iter().position(|known| known == id);
            let by_place = (index < current.len()
                && ((first_load && index == 0) || !new.contains(&current[index])))
            .then_some(index);
            let pick = by_id.or(by_place).filter(|&pick| !used[pick]);
            if let Some(pick) = pick {
                used[pick] = true;
            }
            pick
        })
        .collect()
}

/// The node to show on `scope`: the selected one (`current`, an index into `networks`, the
/// nodes' networks) while it is on that network, else the first node that is, else none.
pub fn pick_in_scope(
    current: Option<usize>,
    networks: &[Network],
    scope: Network,
) -> Option<usize> {
    current
        .filter(|&index| networks.get(index) == Some(&scope))
        .or_else(|| networks.iter().position(|network| *network == scope))
}

/// Where the shell's network goes when the first node's network is `first` (`None` until the
/// backend's list arrives) and was `last` before: to the first node's for the first list, and
/// while it is the only node, when that changes (the first-run wizard or Settings). With
/// several nodes the user picks the network with the tabs, and the first node may be another
/// one after a removal, so its network moves nothing.
fn follow_first_node(
    last: Option<Network>,
    first: Option<Network>,
    several: bool,
) -> Option<Network> {
    let first = first?;
    (last.is_none() || !several)
        .then_some(first)
        .filter(|&network| last != Some(network))
}

/// How long a page shown again keeps its clock for the tick it asked for ([`PageClock`]).
const SHOW_HOLD: Duration = Duration::from_secs(2);

/// The 1 Hz clock, [`AppState::now`]. It stands still while the page is hidden
/// ([`AppState::shown`]: by the webview or by Zeal, which hides its window to the tray without
/// every webview telling the page), where moving it would only wake the pages' clock sites for
/// no one; the backend sends no tick then either. Shown again, it waits for the tick that the
/// show asks for, which brings every current value, or for [`SHOW_HOLD`] when none comes (the
/// mock's ticks keep their own beat; a call may fail). Moved first, it would read the values
/// from before the hide as that old: a node that is fine would read "RPC not answering" until
/// the tick landed.
#[derive(Clone, Copy)]
struct PageClock {
    now: RwSignal<SystemTime>,
    /// Whether the page is shown: [`AppState::shown`], which [`ShownReports`] keeps.
    shown: RwSignal<bool>,
    /// When the page was shown again, until a tick lands or [`SHOW_HOLD`] passes.
    shown_at: StoredValue<Option<SystemTime>>,
}

impl PageClock {
    fn new(now: RwSignal<SystemTime>, shown: RwSignal<bool>) -> Self {
        PageClock {
            now,
            shown,
            shown_at: StoredValue::new(None),
        }
    }

    fn hidden(self) -> bool {
        !self.shown.get_untracked()
    }

    /// The interval's step, each second: the time `now`, unless the page is hidden or waits for
    /// its tick. A wall clock stepped back since the show ends the wait.
    fn second(self, now: SystemTime) {
        if self.hidden() {
            return;
        }
        let waiting = self.shown_at.get_value().is_some_and(|shown| {
            now.duration_since(shown)
                .is_ok_and(|waited| waited < SHOW_HOLD)
        });
        if !waiting {
            self.shown_at.set_value(None);
            self.now.set(now);
        }
    }

    /// The step of a report that the page is shown or hidden (`visibilitychange`, or Zeal's
    /// `window_shown`), once [`ShownReports`] took it: shown at `now`, the clock waits for the
    /// tick.
    fn changed(self, now: SystemTime) {
        if !self.hidden() {
            self.shown_at.set_value(Some(now));
        }
    }

    /// A tick's step, once its values are applied: they are current at `now`, so a clock that
    /// waits for them moves. Otherwise the interval moves it: a move with every tick would wake
    /// the clock sites once more each 5 s.
    fn ticked(self, now: SystemTime) {
        let waiting = self.shown_at.get_value().is_some();
        self.shown_at.set_value(None);
        if waiting && !self.hidden() {
            self.now.set(now);
        }
    }
}

/// Whether the page is hidden (`document.hidden`): the window minimized, or hidden to the tray,
/// as the webview reports it.
fn page_hidden() -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .is_some_and(|document| document.hidden())
}

/// Keeps [`AppState::shown`] from the two reports of whether the page is shown: its
/// `visibilitychange` (`document.hidden`), and Zeal's own hides and shows of its window (the
/// `window_shown` event), which a webview may not report to the page. Hidden by either, the
/// page is hidden.
#[derive(Clone, Copy)]
struct ShownReports {
    shown: RwSignal<bool>,
    /// Zeal hid its window and has not shown it since.
    hidden_by_zeal: StoredValue<bool>,
}

impl ShownReports {
    fn new(shown: RwSignal<bool>) -> Self {
        ShownReports {
            shown,
            hidden_by_zeal: StoredValue::new(false),
        }
    }

    /// A `visibilitychange`: the page's `document.hidden` is `page_hidden`.
    fn page(self, page_hidden: bool) {
        self.set(page_hidden, self.hidden_by_zeal.get_value());
    }

    /// A `window_shown` event: Zeal showed (`true`) or hid its window; the page's
    /// `document.hidden` is `page_hidden`.
    fn window(self, shown: bool, page_hidden: bool) {
        self.hidden_by_zeal.set_value(!shown);
        self.set(page_hidden, !shown);
    }

    fn set(self, page_hidden: bool, hidden_by_zeal: bool) {
        let shown = !page_hidden && !hidden_by_zeal;
        if self.shown.get_untracked() != shown {
            self.shown.set(shown);
        }
    }
}

/// Tells the backend whether the page is shown (`set_ui_visible`): [`AppState::shown`], which is
/// false while Zeal hid its window whatever the page says, so a stray `visibilitychange` cannot
/// start the ticks for a window in the tray. One call at a time, so two calls cannot reach it
/// out of order and leave it thinking a shown page is hidden; each reads the state as it
/// starts.
#[derive(Clone, Copy)]
struct VisibilityReports {
    /// Whether a call is in flight.
    sending: StoredValue<bool>,
    /// Whether a call was asked for since the one in flight read the page's state.
    asked: StoredValue<bool>,
}

impl VisibilityReports {
    fn new() -> Self {
        VisibilityReports {
            sending: StoredValue::new(false),
            asked: StoredValue::new(false),
        }
    }

    /// Sends the page's state now, or once the call in flight returns: the asks made meanwhile
    /// make one call, with the state as it is then.
    fn send(self, state: AppState) {
        if self.ask() {
            let hidden = move || !state.shown.get_untracked();
            spawn_local(self.run(hidden, async move |visible| {
                let result = api::set_ui_visible(visible).await;
                state.report("Telling Zeal whether the window is shown", result);
            }));
        }
    }

    /// Asks for a call. `true`: none is in flight, so the caller runs [`Self::run`] now;
    /// `false`: the one in flight is followed by another when it returns.
    fn ask(self) -> bool {
        self.asked.set_value(true);
        if self.sending.get_value() {
            return false;
        }
        self.sending.set_value(true);
        true
    }

    /// Makes the calls [`Self::ask`] asked for, one at a time: `call` with whether the page is
    /// shown, read from `hidden` as each call starts, until an answer finds no new ask.
    async fn run(self, hidden: impl Fn() -> bool, call: impl AsyncFn(bool)) {
        while self.asked.get_value() {
            self.asked.set_value(false);
            call(!hidden()).await;
        }
        self.sending.set_value(false);
    }
}

/// The node whose log the window streams: the selected one while its Dashboard or Logs page is
/// shown (their cards and lines come from its log) and the window is `visible`; otherwise none
/// (DESIGN-M3-M6 §2.4).
pub fn log_target<N>(tab: Tab, selected: N, visible: bool) -> Option<N> {
    (visible && matches!(tab, Tab::Dashboard | Tab::Logs)).then_some(selected)
}

/// Streams the log of the node [`log_target`] names, and of no other: `subscribe_logs` for a
/// node, which ends the window's previous subscription, to whichever node, and
/// `unsubscribe_logs` for none. One call at a time, so they reach the backend in order, and
/// the asks made meanwhile make one call, for the last target. The first target makes a call
/// even when it is none: the backend may still stream to a page the window had before a reload,
/// whose channel it cannot tell is gone. A node switched away from keeps its log and its
/// analysis, and its badge then comes from the backend's counts ([`NodeState::streams_logs`]);
/// its next subscription replays what the backend keeps, which the node takes in from where it
/// left off.
#[derive(Clone, Copy)]
struct LogStreams {
    /// The node whose log the window should stream.
    wanted: StoredValue<Option<NodeState>>,
    /// The node the last call asked the backend to stream, `Some(None)` for none; `None` before
    /// the first call, while the backend may stream for an earlier page.
    streamed: StoredValue<Option<Option<NodeState>>>,
    /// Whether a call is in flight.
    sending: StoredValue<bool>,
}

impl LogStreams {
    fn new() -> Self {
        LogStreams {
            wanted: StoredValue::new(None),
            streamed: StoredValue::new(None),
            sending: StoredValue::new(false),
        }
    }

    /// Streams `target`'s log from now on, or none.
    fn show(self, state: AppState, target: Option<NodeState>) {
        if self.want(target) {
            spawn_local(
                self.run(async move |target: Option<NodeState>| match target {
                    Some(node) => {
                        // From the line after the last the node took in: the lines before it
                        // need not come again.
                        let since = node.insights.with_untracked(|insights| insights.next_seq());
                        let result = api::subscribe_logs(
                            &node.id(),
                            since,
                            move |batch| state.record_logs(node, batch),
                            state.payload_error(),
                        )
                        .await;
                        let streams = result.is_ok();
                        state.report("Subscribing to logs", result);
                        streams
                    }
                    None => {
                        let result = api::unsubscribe_logs().await;
                        state.report("Ending the log subscription", result);
                        false
                    }
                }),
            );
        }
    }

    /// Notes the target. `true`: no call is in flight, so the caller runs [`Self::run`] now;
    /// `false`: the one in flight is followed by the calls the target needs when it returns.
    fn want(self, target: Option<NodeState>) -> bool {
        self.wanted.set_value(target);
        if self.sending.get_value() {
            return false;
        }
        self.sending.set_value(true);
        true
    }

    /// Makes the calls [`Self::want`] asked for, one at a time, until the backend streams the
    /// wanted node's log, or none: `call` subscribes the node it gets, or ends the subscription
    /// for `None`, and says whether the node's log streams. The node streamed before stops
    /// counting its badge from its log as its call starts.
    async fn run(self, call: impl AsyncFn(Option<NodeState>) -> bool) {
        loop {
            let target = self.wanted.get_value();
            let streamed = self.streamed.get_value();
            if streamed == Some(target) {
                break;
            }
            if let Some(Some(node)) = streamed {
                // `try_set`: a node removed meanwhile may have been disposed of.
                node.streams_logs.try_set(false);
            }
            let streams = call(target).await;
            if let Some(node) = target {
                node.streams_logs.try_set(streams);
            }
            self.streamed.set_value(Some(target));
        }
        self.sending.set_value(false);
    }
}

/// The network the window shows: the chosen scope with several nodes, the node's own with one.
fn shown_network(state: AppState, herd: bool) -> Network {
    if herd {
        state.network.get()
    } else {
        state.first_node().info.with(|info| info.network)
    }
}

/// Feeds a node's state: its snapshots (unless a newer value arrived meanwhile, see
/// [`NodeState::apply_snapshot`]; the listeners for the `status` events and the ticks are
/// already in place) and the run events that a replaced config adds. Its log streams while
/// its page is shown ([`LogStreams`]). Both under the node's owner, so they go with it.
fn subscribe_node(state: AppState, node: NodeState, fetch: impl FnOnce(AppState, NodeState)) {
    node.within(|| {
        fetch(state, node);
        record_config_resets(node);
    });
}

/// One of a node's snapshot reads ([`read_snapshots`]): what its failure is reported as, and
/// the read, which starts when the task awaits it.
type SnapshotRead = (
    &'static str,
    std::pin::Pin<Box<dyn Future<Output = api::ApiResult<Snapshot>>>>,
);

/// Reads a node's snapshots from the backend ([`read_snapshots`]).
fn fetch_snapshots(state: AppState, node: NodeState) {
    let id = node.id();
    let reads: [SnapshotRead; 5] = [
        ("Reading status", {
            let id = id.clone();
            Box::pin(async move { api::get_status(&id).await.map(Snapshot::Status) })
        }),
        ("Reading node stats", {
            let id = id.clone();
            Box::pin(async move { api::get_node_stats(&id).await.map(Snapshot::Stats) })
        }),
        ("Reading node details", {
            let id = id.clone();
            Box::pin(async move { api::get_node_details(&id).await.map(Snapshot::Details) })
        }),
        ("Reading metrics", {
            let id = id.clone();
            Box::pin(async move { api::get_metrics(&id).await.map(Snapshot::Metrics) })
        }),
        (
            "Reading node resources",
            Box::pin(async move { api::get_node_resources(&id).await.map(Snapshot::Resources) }),
        ),
    ];
    read_snapshots(state, node, reads);
}

/// Runs a node's snapshot `reads` one after the other, each answer applied unless a newer
/// value arrived meanwhile ([`NodeState::apply_snapshot`]). Run under the node's owner, the
/// reads stop when the node is disposed of: one that lands after a removal has nowhere to go.
fn read_snapshots(
    state: AppState,
    node: NodeState,
    reads: impl IntoIterator<Item = SnapshotRead> + 'static,
) {
    spawn_local_scoped_with_cancellation(async move {
        for (reading, read) in reads {
            match read.await {
                Ok(snapshot) => node.apply_snapshot(snapshot),
                Err(error) => state.report(reading, Err(error)),
            }
        }
    });
}

/// A reset of the node's config from any page is an event of its run.
fn record_config_resets(node: NodeState) {
    Effect::new(move |previous: Option<u64>| {
        let changed = node.config_changed.get();
        if previous.is_some_and(|previous| previous != changed) {
            node.record_event(config_replaced_event(clock::now()));
        }
        changed
    });
}

/// Whether a subscription of [`subscribe_then_fetch`] has delivered an event yet.
#[derive(Clone, Copy)]
struct EventSeen(StoredValue<bool>);

impl EventSeen {
    fn new() -> Self {
        EventSeen(StoredValue::new(false))
    }

    fn mark(self) {
        self.0.set_value(true);
    }
}

/// The rule for a subscription that comes with a snapshot: subscribe before fetching, so no
/// update falls between the fetch and the subscription; then apply the snapshot only when no
/// event has arrived yet, since an event that arrives while the fetch is in flight is newer
/// than the fetched snapshot. `subscribe` sets up the listeners (reporting their own errors)
/// and calls `seen.mark()` from the one whose events the snapshot duplicates; `fetch` reads
/// the snapshot, `apply` stores it, and `reading` names the fetch in the error if it fails.
async fn subscribe_then_fetch<T, F>(
    state: AppState,
    subscribe: impl AsyncFnOnce(EventSeen),
    fetch: impl FnOnce() -> F,
    reading: &'static str,
    apply: impl FnOnce(T),
) where
    F: Future<Output = api::ApiResult<T>>,
{
    let seen = EventSeen::new();
    subscribe(seen).await;
    fetch_unless_seen(state, seen, fetch, reading, apply).await;
}

/// The fetch of [`subscribe_then_fetch`], once the listener that marks `seen` is in place.
async fn fetch_unless_seen<T, F>(
    state: AppState,
    seen: EventSeen,
    fetch: impl FnOnce() -> F,
    reading: &'static str,
    apply: impl FnOnce(T),
) where
    F: Future<Output = api::ApiResult<T>>,
{
    match fetch().await {
        Ok(snapshot) if !seen.0.get_value() => apply(snapshot),
        Ok(_) => {}
        Err(error) => state.report(reading, Err(error)),
    }
}

#[component]
pub fn App() -> impl IntoView {
    // A placeholder for the first node until the backend's list arrives: the pages render it
    // while connecting, and the list fills it in.
    let node = NodeState::new(node_state::placeholder());
    // The add-node dialog, opened from the sidebar, the overview and Settings → Nodes. What had
    // focus before it opened: the app turns inert under it, which takes focus away, so the
    // opener notes it first.
    let adding = RwSignal::new(false);
    let return_focus = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let open_add = Callback::new(move |()| {
        let active = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok());
        return_focus.set_value(active);
        adding.set(true);
    });
    let nodes = RwSignal::new(vec![node]);
    let memory_carrier = Memo::new(move |previous: Option<&Option<NodeId>>| {
        let memory: Vec<_> = nodes.with(|nodes| {
            nodes
                .iter()
                .map(|node| {
                    let id = node.info.with(|info| info.id.clone());
                    (id, node.memory_figure())
                })
                .collect()
        });
        memory_carrier(&memory, previous.and_then(Option::as_ref))
    });
    let state = AppState {
        tab: RwSignal::new(Tab::Dashboard),
        docs_section: RwSignal::new(DocsSection::Book),
        nodes,
        nodes_loaded: RwSignal::new(false),
        default_data_dir: RwSignal::new(None),
        selected: RwSignal::new(node),
        network: RwSignal::new(Network::Mainnet),
        settings: RwSignal::new(None),
        resolved_dark: RwSignal::new(true),
        preview_theme: RwSignal::new(None),
        now: RwSignal::new(clock::now()),
        shown: RwSignal::new(!page_hidden()),
        backend_error: RwSignal::new(None),
        update: RwSignal::new(None),
        update_health: RwSignal::new(None),
        log_filter_request: RwSignal::new(None),
        machine: RwSignal::new(None),
        machine_history: RwSignal::new(machine_history()),
        memory_carrier,
        add_node: open_add,
        herds: RwSignal::new(Vec::new()),
    };
    provide_context(state);
    theme::init(&state);

    // The clock and the backend's ticks and herd events stand still while the page is hidden
    // (the window minimized or hidden to the tray), where no one sees them. Shown again, the
    // backend sends a tick with every current value, and the clock moves with it.
    let page_clock = PageClock::new(state.now, state.shown);
    set_interval(
        move || page_clock.second(clock::now()),
        Duration::from_secs(1),
    );
    let reports = VisibilityReports::new();
    let shown = ShownReports::new(state.shown);
    let visibility = window_event_listener(ev::visibilitychange, move |_| {
        shown.page(page_hidden());
        page_clock.changed(clock::now());
        reports.send(state);
    });
    on_cleanup(move || visibility.remove());
    // Zeal's own hides and shows: the backend follows them itself, and is told again what the
    // page's state is now, since a `set_ui_visible` the page sent as the window changed may
    // reach it after Zeal's own (a show brings a tick either way).
    spawn_local(async move {
        let result = api::on_window_shown(
            move |window_shown| {
                shown.window(window_shown, page_hidden());
                page_clock.changed(clock::now());
                reports.send(state);
            },
            state.payload_error(),
        )
        .await;
        state.report("Listening for the window's hides and shows", result);
    });

    // Every node's events and the ticks are listened to before any snapshot is read: the node
    // list (with its own snapshot, see `subscribe_then_fetch`), each node's status, and the
    // ticks, which carry each node's statistics, details, metrics and resources to the node
    // they name, and the computer's resources. A value for a node the list has not brought
    // yet is dropped: that node's snapshots are read once it appears. The computer's own
    // snapshot is read once the tick listener is in place.
    spawn_local(async move {
        let machine_seen = EventSeen::new();
        subscribe_then_fetch(
            state,
            async move |seen| {
                let result = api::on_nodes(
                    move |list| {
                        seen.mark();
                        state.apply_nodes(list);
                    },
                    state.payload_error(),
                )
                .await;
                state.report("Listening for nodes", result);
                let result = api::on_status(
                    move |event| {
                        if let Some(node) = state.find(&event.node) {
                            node.mark_seen(|seen| &mut seen.status);
                            node.record_status(event.value);
                        }
                    },
                    state.payload_error(),
                )
                .await;
                state.report("Listening for status", result);
                // `stale_process` may have been emitted before this listener existed; the
                // status snapshot's `stale` covers that case.
                let result = api::on_stale_process(
                    move |event| {
                        if let Some(node) = state.find(&event.node) {
                            node.record_stale(event.value);
                        }
                    },
                    state.payload_error(),
                )
                .await;
                state.report("Listening for stale processes", result);
                let result = api::on_tick(
                    move |tick| {
                        if tick.machine.is_some() {
                            machine_seen.mark();
                        }
                        state.apply_tick(tick);
                        page_clock.ticked(clock::now());
                    },
                    state.payload_error(),
                )
                .await;
                state.report("Listening for ticks", result);
            },
            api::list_nodes,
            "Reading the nodes",
            move |list| state.apply_nodes(list),
        )
        .await;
        // Once the list is in, so no node's values are dropped: shown, the page gets a tick with
        // every current value, the values without a snapshot of their own included.
        reports.send(state);
        fetch_unless_seen(
            state,
            machine_seen,
            api::get_machine_resources,
            "Reading the computer's resources",
            move |machine| state.record_machine(machine),
        )
        .await;
    });
    // `update_info` carries the state too, and the backend sends it right after each
    // `update_state`, so the info event and the snapshot are enough. An `update_state` only
    // moves a loaded info along a little earlier.
    spawn_local(subscribe_then_fetch(
        state,
        async move |seen| {
            let result = api::on_update_info(
                move |info| {
                    seen.mark();
                    state.record_update(info);
                },
                state.payload_error(),
            )
            .await;
            state.report("Listening for updates", result);
            let result = api::on_update_state(
                move |update_state| state.record_update_state(update_state),
                state.payload_error(),
            )
            .await;
            state.report("Listening for update states", result);
            let result = api::on_update_health_failed(
                move |failure| state.update_health.set(Some(failure)),
                state.payload_error(),
            )
            .await;
            state.report("Listening for update health", result);
        },
        api::get_update_info,
        "Reading the update state",
        move |info| state.record_update(info),
    ));
    // Each network's herd comes as an event of its own, plus a snapshot of both: the snapshot
    // keeps only the networks no event has brought yet.
    spawn_local(async move {
        let seen = StoredValue::new(Vec::<Network>::new());
        let result = api::on_herd(
            move |view| {
                seen.update_value(|seen| {
                    if !seen.contains(&view.network) {
                        seen.push(view.network);
                    }
                });
                state.record_herd(view);
            },
            state.payload_error(),
        )
        .await;
        state.report("Listening for the herd", result);
        match api::get_herd().await {
            Ok(views) => {
                for view in views {
                    if !seen.with_value(|seen| seen.contains(&view.network)) {
                        state.record_herd(view);
                    }
                }
            }
            Err(error) => state.report("Reading the herd", Err(error)),
        }
    });
    spawn_local(async move {
        match api::get_settings().await {
            Ok(settings) => state.settings.set(Some(settings)),
            Err(error) => state.report("Reading settings", Err(error)),
        }
    });
    spawn_local(async move {
        if let Ok(info) = api::get_first_run_info().await {
            state.default_data_dir.set(Some(info.default_data_dir));
        }
    });

    // Ctrl (or Cmd) + 1..6 switch tabs. The modifier keeps the shortcut out of the way of typing,
    // so it works while an input has focus too; a handler that already claimed the key wins.
    let shortcuts = window_event_listener(ev::keydown, move |event| {
        if event.default_prevented() || !(event.ctrl_key() || event.meta_key()) || event.alt_key() {
            return;
        }
        if let Some(tab) = Tab::from_shortcut(&event.key(), &event.code()) {
            event.prevent_default();
            state.tab.set(tab);
        }
    });
    on_cleanup(move || shortcuts.remove());

    // Opening the Logs page clears its badge, and so does picking another node while it is
    // open; `AppState::record_logs` covers the batches that arrive while it is shown, and the
    // effect runs again as the backend's counts move (`NodeState::mark_problems_seen` reads
    // them). The Logs page itself has no part in the rule.
    Effect::new(move |_| {
        let node = state.node();
        if state.tab.get() == Tab::Logs {
            node.mark_problems_seen();
        }
    });

    // The window streams the log of the node whose Dashboard or Logs page it shows, once the
    // backend's list is in (the placeholder's id is a guess), and of none otherwise. The first
    // run makes a call either way, which ends a stream a reload left behind.
    let log_streams = LogStreams::new();
    Effect::new(move |_| {
        let target = state
            .nodes_loaded
            .get()
            .then(|| log_target(state.tab.get(), state.selected.get(), state.shown.get()));
        log_streams.show(state, target.flatten());
    });

    // The shell shows the first node's network once the backend's list says which it is, and
    // while it is the only node moves with it when the first-run wizard or Settings changes it
    // ([`follow_first_node`]).
    Effect::new(move |last: Option<Option<Network>>| {
        let network = state
            .nodes_loaded
            .get()
            .then(|| state.first_node().info.with(|info| info.network));
        if let Some(network) = follow_first_node(last.flatten(), network, state.herd()) {
            state.network.set(network);
        }
        network
    });
    // With one node left there is no overview and no node header: its pages are the tab
    // bar's.
    Effect::new(move |_| {
        let tab = state.tab.get();
        if !state.herd() && matches!(tab, Tab::Overview | Tab::NodeSettings) {
            state.tab.set(Tab::Dashboard);
        }
    });
    // A change of network keeps the shell on that network: the selected node becomes the
    // first node there, or the overview shows its empty state.
    Effect::new(move |_| {
        let scope = state.network.get();
        let nodes = state.nodes.get_untracked();
        let selected = state.selected.get_untracked();
        let networks: Vec<Network> = nodes
            .iter()
            .map(|node| node.info.with_untracked(|info| info.network))
            .collect();
        let current = nodes.iter().position(|node| *node == selected);
        match pick_in_scope(current, &networks, scope) {
            Some(index) => {
                if nodes[index] != selected {
                    state.selected.set(nodes[index]);
                }
            }
            None => {
                if state.tab.get_untracked().is_node_tab() && nodes.len() > 1 {
                    state.tab.set(Tab::Overview);
                }
            }
        }
    });
    // And the other way round: a node page shown any other way (a node just added, the
    // backend node after its network changed, a shortcut to a node page while the network
    // shown has no nodes) brings its node's network along, so a node never shows under the
    // other network's tab and band. The network is read untracked: a network the user picks
    // moves the selection (above) and is not undone here.
    Effect::new(move |_| {
        let network = state.node().info.with(|info| info.network);
        if state.tab.get().is_node_tab() && state.network.get_untracked() != network {
            state.network.set(network);
        }
    });

    // Only the page on screen is mounted, and the pages with an unsaved draft
    // ([`Tab::stays_mounted`]), which are hidden instead so the draft survives a switch of
    // tabs. Each page is the tab panel of its tab button in the header.
    let mounted = move |tab: Tab| move || tab.mounted(state.tab.get());
    let hidden = move |tab: Tab| move || state.tab.get() != tab;
    // While the first-run wizard is open, the app behind it takes no input.
    let first_run_open = RwSignal::new(false);
    // Several nodes: a sidebar of nodes replaces the tab bar (docs/MULTI-NODE.md).
    let herd = Memo::new(move |_| state.herd());
    // The launcher's own pages are tab panels of the tab bar; with several nodes the sidebar
    // opens them instead, so they are named regions without a tab.
    let panel_role = move || if herd.get() { "region" } else { "tabpanel" };
    let labelled_by = move |tab: Tab| move || (!herd.get()).then(|| tab.button_id());
    let labelled = move |tab: Tab| move || herd.get().then(|| tab.label());

    view! {
        <style>{crate::CHANNELS_CSS}</style>
        <style>{crate::DOCS_CSS}</style>
        <div
            class="app"
            class:app-herd=herd
            class:scope-testnet=move || shown_network(state, herd.get()) == Network::Testnet
            inert=move || first_run_open.get() || adding.get()
        >
            {move || herd.get().then(|| view! { <Sidebar on_add=open_add /> })}
            <div class="app-body">
            <header class="app-header">
                {move || if herd.get() { view! { <HerdHeader /> }.into_any() } else { view! { <Nav /> }.into_any() }}
                <Show when=move || !herd.get() || state.tab.get().is_node_tab()>
                    <StatusStrip />
                </Show>
                <StaleBanner />
                <UpdateBanner />
                <HealthFailureBanner />
                {move || {
                    state
                        .backend_error
                        .get()
                        .map(|error| {
                            view! {
                                <div class="banner banner-error" role="alert">
                                    <span>{error}</span>
                                    <button
                                        class="link"
                                        on:click=move |_| state.backend_error.set(None)
                                    >
                                        "Dismiss"
                                    </button>
                                </div>
                            }
                        })
                }}
            </header>
            <main class="app-main">
                <Show when=mounted(Tab::Overview)>
                    <section
                        class="page page-overview"
                        role="region"
                        id=Tab::Overview.page_id()
                        aria-label="Overview"
                        hidden=hidden(Tab::Overview)
                    >
                        <Overview on_add=open_add />
                    </section>
                </Show>
                <Show when=mounted(Tab::Dashboard)>
                    <section
                        class="page"
                        role="tabpanel"
                        id=Tab::Dashboard.page_id()
                        aria-labelledby=Tab::Dashboard.button_id()
                        hidden=hidden(Tab::Dashboard)
                    >
                        <Dashboard />
                    </section>
                </Show>
                <Show when=mounted(Tab::Logs)>
                    <section
                        class="page page-logs"
                        role="tabpanel"
                        id=Tab::Logs.page_id()
                        aria-labelledby=Tab::Logs.button_id()
                        hidden=hidden(Tab::Logs)
                    >
                        <Logs />
                    </section>
                </Show>
                <Show when=mounted(Tab::Grafana)>
                    <section
                        class="page page-grafana"
                        role=panel_role
                        id=Tab::Grafana.page_id()
                        aria-labelledby=labelled_by(Tab::Grafana)
                        aria-label=labelled(Tab::Grafana)
                        hidden=hidden(Tab::Grafana)
                    >
                        <Grafana />
                    </section>
                </Show>
                <Show when=mounted(Tab::Configure)>
                    <section
                        class="page"
                        role="tabpanel"
                        id=Tab::Configure.page_id()
                        aria-labelledby=Tab::Configure.button_id()
                        hidden=hidden(Tab::Configure)
                    >
                        <Configure />
                    </section>
                </Show>
                <Show when=mounted(Tab::Docs)>
                    <section
                        class="page page-docs"
                        role="tabpanel"
                        id=Tab::Docs.page_id()
                        aria-labelledby=Tab::Docs.button_id()
                        hidden=hidden(Tab::Docs)
                    >
                        <Docs />
                    </section>
                </Show>
                <Show when=mounted(Tab::NodeSettings)>
                    <section
                        class="page"
                        role="tabpanel"
                        id=Tab::NodeSettings.page_id()
                        aria-labelledby=Tab::NodeSettings.button_id()
                        hidden=hidden(Tab::NodeSettings)
                    >
                        <NodeSettings />
                    </section>
                </Show>
                <Show when=mounted(Tab::Settings)>
                    <section
                        class="page"
                        role=panel_role
                        id=Tab::Settings.page_id()
                        aria-labelledby=labelled_by(Tab::Settings)
                        aria-label=labelled(Tab::Settings)
                        hidden=hidden(Tab::Settings)
                    >
                        <SettingsPage />
                    </section>
                </Show>
            </main>
            </div>
        </div>
        <FirstRun open=first_run_open />
        <AddNode open=adding return_focus />
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::NodeStats;

    use super::*;

    #[test]
    fn a_page_shown_again_keeps_its_clock_until_its_tick_lands() {
        use launcher_types::{NodeKind, Phase, Status};

        use crate::node_summary::{Tone, summarize};

        let at = |millis: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(millis);
        let stats = |updated_at| NodeStats {
            height: 1_500_000,
            estimated_height: 3_000_000,
            best: None,
            verification_progress: 0.5,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at,
        };
        let running = Status {
            phase: Phase::Running,
            ..Status::default()
        };
        let owner = Owner::new();
        owner.with(|| {
            let now = RwSignal::new(at(0));
            let shown = RwSignal::new(true);
            let clock = PageClock::new(now, shown);
            // The page's own reports, as the `visibilitychange` listener applies them.
            let page = |hidden: bool, at: SystemTime| {
                shown.set(!hidden);
                clock.changed(at);
            };
            // A syncing node's line in the sidebar, at the clock's time.
            let summary = |stats: &NodeStats| {
                let summary =
                    summarize(NodeKind::Zebrad, &running, Some(stats), now.get_untracked());
                (summary.tone, summary.text)
            };
            let syncing = (Tone::Busy, "Syncing 50.0 %".to_owned());

            // Shown, each second reads the time.
            clock.second(at(1_000));
            clock.second(at(2_000));
            assert_eq!(now.get_untracked(), at(2_000));
            // The last tick before the hide.
            let before = stats(at(1_500));

            // Minimized: the event, then ten minutes of seconds, find the page hidden.
            page(true, at(2_400));
            for second in 3..=600 {
                clock.second(at(second * 1_000));
            }
            assert_eq!(now.get_untracked(), at(2_000), "still while hidden");

            // Shown again: until the tick lands, the values from before the hide are as old as
            // they were then, not ten minutes, so the node does not read "RPC not answering".
            page(false, at(600_700));
            assert_eq!(now.get_untracked(), at(2_000));
            clock.second(at(601_000));
            assert_eq!(now.get_untracked(), at(2_000), "no tick yet");
            assert_eq!(summary(&before), syncing);
            // The tick brings the values of now, and the clock moves with it.
            let fresh = stats(at(600_900));
            clock.ticked(at(601_050));
            assert_eq!(now.get_untracked(), at(601_050));
            assert_eq!(summary(&fresh), syncing);
            clock.second(at(602_000));
            assert_eq!(now.get_untracked(), at(602_000));
            // A tick that no show waits for leaves the clock to the interval.
            clock.ticked(at(602_200));
            assert_eq!(now.get_untracked(), at(602_000));

            // Shown again, but no tick comes (the mock's keep their own beat; a call failed):
            // the clock moves once SHOW_HOLD has passed.
            page(true, at(602_400));
            clock.second(at(603_000));
            page(false, at(700_700));
            clock.second(at(701_000));
            clock.second(at(702_000));
            assert_eq!(now.get_untracked(), at(602_000));
            clock.second(at(703_000));
            assert_eq!(now.get_untracked(), at(703_000));

            // A wall clock stepped back since the show ends the wait.
            page(false, at(800_000));
            clock.second(at(500_000));
            assert_eq!(now.get_untracked(), at(500_000));

            // A tick while hidden (the mock's) leaves the clock still.
            page(true, at(500_400));
            clock.ticked(at(505_000));
            assert_eq!(now.get_untracked(), at(500_000));
        });
    }

    /// M3 review: the clock read only `document.hidden`, so on a webview that does not tell the
    /// page when Zeal hides its window to the tray (the case `window_shown` exists for), it kept
    /// moving every second, and every clock site with it, while no tick came; and a show from
    /// the tray did not wait for its tick, so the values from before the hide read as old as
    /// the hide was long. It now follows `AppState::shown`, Zeal's hides included.
    #[test]
    fn a_window_zeal_hid_stops_the_clock_and_its_show_waits_for_the_tick() {
        let at = |millis: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(millis);
        let owner = Owner::new();
        owner.with(|| {
            let now = RwSignal::new(at(0));
            let shown = RwSignal::new(true);
            let clock = PageClock::new(now, shown);
            let reports = ShownReports::new(shown);
            // As the `window_shown` handler: the report, then the clock's step.
            let window = |window_shown: bool, at: SystemTime| {
                reports.window(window_shown, false);
                clock.changed(at);
            };
            clock.second(at(1_000));
            assert_eq!(now.get_untracked(), at(1_000));

            // Hidden to the tray; the page still says it is shown.
            window(false, at(1_500));
            for second in 2..=120 {
                clock.second(at(second * 1_000));
            }
            assert_eq!(now.get_untracked(), at(1_000), "still while in the tray");

            // Shown from the tray: the clock waits for the tick the show brings.
            window(true, at(120_200));
            clock.second(at(121_000));
            assert_eq!(now.get_untracked(), at(1_000), "no tick yet");
            clock.ticked(at(121_300));
            assert_eq!(now.get_untracked(), at(121_300));
            clock.second(at(122_000));
            assert_eq!(now.get_untracked(), at(122_000));
        });
    }

    /// Review of 592be95: with `close_to_tray`, closing the window hides it, and a webview
    /// that sends no `visibilitychange` for that left `AppState.shown` true, so the Dashboard
    /// kept asking for peers every 15 s while Zeal sat in the tray. Zeal's own hide now hides
    /// the page too.
    #[test]
    fn a_window_zeal_hid_is_hidden_whatever_the_page_says() {
        let owner = Owner::new();
        owner.with(|| {
            let shown = RwSignal::new(true);
            let reports = ShownReports::new(shown);
            // Hidden to the tray, with no `visibilitychange`; shown again from the tray.
            reports.window(false, false);
            assert!(!shown.get_untracked());
            reports.window(true, false);
            assert!(shown.get_untracked());
            // Minimized: the page's report alone.
            reports.page(true);
            assert!(!shown.get_untracked());
            reports.page(false);
            assert!(shown.get_untracked());
            // A webview that reports the hide too, and the show after Zeal's event or before.
            reports.page(true);
            reports.window(false, true);
            reports.window(true, true);
            assert!(!shown.get_untracked(), "the page is still hidden");
            reports.page(false);
            assert!(shown.get_untracked());
            reports.window(false, false);
            reports.page(false);
            assert!(!shown.get_untracked(), "Zeal has not shown it yet");
            reports.window(true, false);
            assert!(shown.get_untracked());
        });
    }

    #[test]
    fn asks_during_a_call_make_one_more_call_with_the_state_then() {
        use std::{
            cell::{Cell, RefCell},
            future::{Future, poll_fn},
            pin::pin,
            rc::Rc,
            task::{Context, Poll, Waker},
        };

        let owner = Owner::new();
        owner.with(|| {
            let reports = VisibilityReports::new();
            let hidden = Rc::new(Cell::new(false));
            // Each call's `visible`, in order, and how many of them the backend answered.
            let calls = Rc::new(RefCell::new(Vec::new()));
            let answered = Rc::new(Cell::new(0));
            let call = {
                let (calls, answered) = (Rc::clone(&calls), Rc::clone(&answered));
                async move |visible: bool| {
                    let index = {
                        let mut calls = calls.borrow_mut();
                        calls.push(visible);
                        calls.len() - 1
                    };
                    poll_fn(|_| {
                        if answered.get() > index {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                }
            };
            let page_hidden = {
                let hidden = Rc::clone(&hidden);
                move || hidden.get()
            };
            let mut context = Context::from_waker(Waker::noop());

            assert!(
                reports.ask(),
                "nothing in flight: the caller runs the calls"
            );
            let mut run = pin!(reports.run(page_hidden, call));
            assert!(run.as_mut().poll(&mut context).is_pending());
            assert_eq!(*calls.borrow(), [true]);

            // Hidden, shown and hidden again while the call is in flight: no call of its own.
            for state in [true, false, true] {
                hidden.set(state);
                assert!(!reports.ask(), "a call is in flight");
            }
            assert!(run.as_mut().poll(&mut context).is_pending());
            assert_eq!(*calls.borrow(), [true], "one call at a time");

            // Answered: one more call, with the page's state then.
            answered.set(1);
            assert!(run.as_mut().poll(&mut context).is_pending());
            assert_eq!(*calls.borrow(), [true, false]);

            // Shown while that one is in flight: the last call says shown, as the page is.
            hidden.set(false);
            assert!(!reports.ask());
            answered.set(2);
            assert!(run.as_mut().poll(&mut context).is_pending());
            assert_eq!(*calls.borrow(), [true, false, true]);
            answered.set(3);
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert_eq!(calls.borrow().len(), 3, "no ask was left");

            // Nothing in flight any more: the next ask runs the calls again.
            assert!(reports.ask());
        });
    }

    #[test]
    fn only_the_shown_nodes_log_is_subscribed() {
        // The node's Dashboard and Logs pages show its log, as lines or as their analysis.
        assert_eq!(log_target(Tab::Dashboard, "b", true), Some("b"));
        assert_eq!(log_target(Tab::Logs, "a", true), Some("a"));
        // No other page shows a node's log.
        for tab in [
            Tab::Overview,
            Tab::Grafana,
            Tab::Configure,
            Tab::Docs,
            Tab::NodeSettings,
            Tab::Settings,
        ] {
            assert_eq!(log_target(tab, "a", true), None, "{tab:?}");
        }
        // Nor does a hidden window.
        assert_eq!(log_target(Tab::Dashboard, "a", false), None);
        assert_eq!(log_target(Tab::Logs, "a", false), None);
    }

    /// The calls of a [`LogStreams`]: the target of each one, and an answer for each that
    /// `answer` let through.
    struct Calls {
        targets: std::rc::Rc<std::cell::RefCell<Vec<Option<NodeState>>>>,
        answered: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl Calls {
        fn new() -> Self {
            Calls {
                targets: Default::default(),
                answered: Default::default(),
            }
        }

        /// A call that waits for its answer and says the subscription answered.
        fn call(&self) -> impl AsyncFn(Option<NodeState>) -> bool {
            let (targets, answered) = (self.targets.clone(), self.answered.clone());
            async move |target| {
                let index = {
                    let mut targets = targets.borrow_mut();
                    targets.push(target);
                    targets.len() - 1
                };
                std::future::poll_fn(|_| {
                    if answered.get() > index {
                        std::task::Poll::Ready(())
                    } else {
                        std::task::Poll::Pending
                    }
                })
                .await;
                true
            }
        }
    }

    /// A node the window no longer shows keeps the log lines and the analysis it received; its
    /// badge then counts from the backend's counts, and its next subscription only adds to
    /// them. The calls go one at a time, the last target winning.
    #[test]
    fn a_node_switched_away_keeps_its_insights() {
        use std::{
            future::Future,
            pin::pin,
            task::{Context, Waker},
        };

        use launcher_types::{LogCounts, LogLevel, LogStream};

        let line = |seq, level| LogLine {
            seq,
            stream: LogStream::Stdout,
            timestamp: None,
            level: Some(level),
            spans: None,
            target: Some("zebrad::components::sync".into()),
            message: format!("line {seq}"),
            dropped: None,
        };
        let owner = Owner::new();
        owner.with(|| {
            let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
            let first = NodeState::new_at(node_state::placeholder(), at(0));
            let second = NodeState::new_at(node_state::placeholder(), at(0));
            let streams = LogStreams::new();
            let calls = Calls::new();
            let mut context = Context::from_waker(Waker::noop());

            assert!(streams.want(Some(first)), "nothing in flight");
            let mut run = pin!(streams.run(calls.call()));
            assert!(run.as_mut().poll(&mut context).is_pending());
            calls.answered.set(1);
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert!(first.streams_logs.get_untracked());
            first.record_logs_at(
                vec![line(0, LogLevel::Info), line(1, LogLevel::Warn)],
                false,
                at(10),
            );
            let (logs, insights) = (first.logs.get_untracked(), first.insights.get_untracked());
            assert_eq!(untrack(|| first.unseen_problems()), 1);

            // The second node's page, then the overview, then the second node's page again,
            // while the first call is out: one more call, for the second node.
            assert!(streams.want(Some(second)));
            let mut run = pin!(streams.run(calls.call()));
            assert!(run.as_mut().poll(&mut context).is_pending());
            assert!(!first.streams_logs.get_untracked(), "switched away");
            assert!(!streams.want(None), "a call is out");
            assert!(!streams.want(Some(second)));
            calls.answered.set(2);
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert_eq!(*calls.targets.borrow(), [Some(first), Some(second)]);
            assert!(second.streams_logs.get_untracked());

            // The first node keeps what it received, and its badge comes from the backend's
            // counts: its warning and the two problems it logged since.
            assert_eq!(first.logs.get_untracked(), logs);
            assert_eq!(first.insights.get_untracked(), insights);
            first.log_counts.set(LogCounts {
                run: 1,
                warn: 2,
                error: 1,
                stderr: 0,
                problems_total: 3,
            });
            assert_eq!(untrack(|| first.unseen_problems()), 3);

            // Shown again: the replay repeats what it has and brings the rest.
            assert!(streams.want(Some(first)));
            let mut run = pin!(streams.run(calls.call()));
            calls.answered.set(3);
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert!(first.streams_logs.get_untracked());
            assert!(!second.streams_logs.get_untracked());
            first.record_logs_at(
                vec![
                    line(0, LogLevel::Info),
                    line(1, LogLevel::Warn),
                    line(2, LogLevel::Error),
                    line(3, LogLevel::Warn),
                ],
                false,
                at(20),
            );
            assert_eq!(untrack(|| first.unseen_problems()), 3);
            assert_eq!(first.logs.with_untracked(|logs| logs.len()), 4);
        });
    }

    /// A reloaded page may find the backend still streaming a node's log to the page before
    /// it, whose channel the backend cannot tell is gone, while the first page shows no node's
    /// log (several nodes open on the Overview): its first target makes a call even when it is
    /// none, and only the first.
    #[test]
    fn the_first_target_ends_an_earlier_pages_stream_even_when_it_is_none() {
        use std::{
            future::Future,
            pin::pin,
            task::{Context, Waker},
        };

        let owner = Owner::new();
        owner.with(|| {
            let node = NodeState::new_at(node_state::placeholder(), SystemTime::UNIX_EPOCH);
            let streams = LogStreams::new();
            let calls = Calls::new();
            let mut context = Context::from_waker(Waker::noop());

            assert!(streams.want(None), "nothing in flight");
            let mut run = pin!(streams.run(calls.call()));
            assert!(run.as_mut().poll(&mut context).is_pending());
            calls.answered.set(1);
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert_eq!(*calls.targets.borrow(), [None], "one call, for none");

            // Known to stream none now, a page that shows none makes no call.
            assert!(streams.want(None));
            let mut run = pin!(streams.run(calls.call()));
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert_eq!(*calls.targets.borrow(), [None], "no second call");

            // A node's page subscribes it, and a page that shows none ends that.
            assert!(streams.want(Some(node)));
            let mut run = pin!(streams.run(calls.call()));
            calls.answered.set(2);
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert!(node.streams_logs.get_untracked());
            assert!(streams.want(None));
            let mut run = pin!(streams.run(calls.call()));
            calls.answered.set(3);
            assert!(run.as_mut().poll(&mut context).is_ready());
            assert!(!node.streams_logs.get_untracked());
            assert_eq!(*calls.targets.borrow(), [None, Some(node), None]);
        });
    }

    #[test]
    fn a_change_of_network_keeps_or_moves_the_selection() {
        use Network::{Mainnet, Testnet};
        let networks = [Mainnet, Mainnet, Testnet, Testnet];
        // The selected node stays while it is on the network.
        assert_eq!(pick_in_scope(Some(3), &networks, Testnet), Some(3));
        // Otherwise the first node on the network is shown.
        assert_eq!(pick_in_scope(Some(0), &networks, Testnet), Some(2));
        assert_eq!(pick_in_scope(None, &networks, Mainnet), Some(0));
        // A network without nodes has nothing to show.
        assert_eq!(pick_in_scope(Some(1), &[Mainnet, Mainnet], Testnet), None);
    }

    #[test]
    fn the_shell_follows_the_first_nodes_network_for_the_first_list_and_one_node() {
        use Network::{Mainnet, Testnet};
        // Nothing to follow before the list arrives.
        assert_eq!(follow_first_node(None, None, false), None);
        // The first list: the first node's network, also with several nodes (a herd of
        // Testnet nodes opens on Testnet).
        assert_eq!(follow_first_node(None, Some(Testnet), true), Some(Testnet));
        assert_eq!(follow_first_node(None, Some(Mainnet), false), Some(Mainnet));
        // One node: the first-run wizard or Settings moved it.
        assert_eq!(
            follow_first_node(Some(Mainnet), Some(Testnet), false),
            Some(Testnet)
        );
        assert_eq!(follow_first_node(Some(Mainnet), Some(Mainnet), false), None);
        // Several nodes: removing the first one makes a Testnet node first, and the window
        // stays on the network the user picked.
        assert_eq!(follow_first_node(Some(Mainnet), Some(Testnet), true), None);
    }

    #[test]
    fn a_node_keeps_its_state_by_id_or_by_its_place_when_the_first_run_renamed_it() {
        let id = |text: &str| NodeId::new(text).unwrap();
        let (main, test, other) = (
            id("zebrad-mainnet"),
            id("zebrad-testnet"),
            id("zebrad-mainnet-2"),
        );
        // The same nodes keep their states, whatever their order.
        assert_eq!(
            reuse_plan(
                &[main.clone(), test.clone()],
                &[test.clone(), main.clone()],
                false
            ),
            [Some(1), Some(0)]
        );
        // A new node gets a fresh state; a gone one is not reused for it while its place is
        // taken by a node that stays.
        assert_eq!(
            reuse_plan(
                &[main.clone(), test.clone()],
                &[test.clone(), other.clone()],
                false
            ),
            [Some(1), None]
        );
        assert_eq!(
            reuse_plan(
                &[main.clone(), test.clone()],
                &[other.clone(), main.clone()],
                false
            ),
            [None, Some(0)]
        );
        // The first run gave the first node its network's id: the same place keeps the state.
        assert_eq!(
            reuse_plan(
                std::slice::from_ref(&main),
                std::slice::from_ref(&test),
                false
            ),
            [Some(0)]
        );
        // The first list fills the placeholder whatever the first node's id.
        assert_eq!(
            reuse_plan(
                std::slice::from_ref(&main),
                &[test.clone(), other.clone()],
                true
            ),
            [Some(0), None]
        );
        assert_eq!(
            reuse_plan(
                std::slice::from_ref(&main),
                std::slice::from_ref(&main),
                true
            ),
            [Some(0)]
        );
    }

    #[test]
    fn an_event_before_the_node_list_goes_nowhere() {
        let id = |text: &str| NodeId::new(text).unwrap();
        let (main, test) = (id("zebrad-mainnet"), id("zebrad-testnet"));
        // The placeholder carries the id `zebrad-mainnet`, but the first node may be
        // `zebrad-testnet` and the Mainnet node another: its events must not fill the
        // placeholder, which the first list hands to the first node.
        assert_eq!(event_target(false, [main.clone()].into_iter(), &main), None);
        // Once the list arrived, an event goes to the node with its id.
        assert_eq!(
            event_target(true, [test.clone(), main.clone()].into_iter(), &main),
            Some(1)
        );
        assert_eq!(event_target(true, [test].into_iter(), &main), None);
    }

    #[test]
    fn a_tick_for_an_unknown_node_is_dropped() {
        let id = |text: &str| NodeId::new(text).unwrap();
        let stats = |height| NodeStats {
            height,
            estimated_height: 3_000_000,
            best: None,
            verification_progress: 0.5,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: std::time::UNIX_EPOCH + Duration::from_secs(height),
        };
        let tick = |node: &str, height| NodeTick {
            id: id(node),
            stats: Some(Some(stats(height))),
            details: None,
            rpc_error: None,
            metrics: None,
            resources: None,
            ended: None,
            logs: None,
        };
        let owner = Owner::new();
        owner.with(|| {
            let state = |node: &str| {
                let info = NodeInfo {
                    id: id(node),
                    ..node_state::placeholder()
                };
                NodeState::new_at(info, std::time::UNIX_EPOCH)
            };
            let (main, test) = (state("zebrad-mainnet"), state("zebrad-testnet"));

            // Before the list, even the placeholder's id gets nothing: the first list may hand
            // it to another node.
            apply_node_ticks(false, &[main], vec![tick("zebrad-mainnet", 100)]);
            assert_eq!(main.stats.get_untracked(), None);
            assert_eq!(main.seen.get_value(), node_state::Seen::default());

            // Then each node gets its own, and a node not in the list nothing, nor anyone else.
            apply_node_ticks(
                true,
                &[main, test],
                vec![tick("zakura-mainnet", 300), tick("zebrad-mainnet", 101)],
            );
            assert_eq!(main.stats.get_untracked(), Some(stats(101)));
            assert_eq!(test.stats.get_untracked(), None);
            assert_eq!(test.seen.get_value(), node_state::Seen::default());
        });
    }

    #[test]
    fn tabs_are_numbered_in_order() {
        assert_eq!(Tab::Dashboard.number(), 1);
        assert_eq!(Tab::Grafana.number(), 3);
        assert_eq!(Tab::Docs.number(), 5);
        assert_eq!(Tab::Settings.number(), 6);
    }

    #[test]
    fn steps_wrap_around_the_tab_bar() {
        assert_eq!(Tab::Dashboard.step(1), Tab::Logs);
        assert_eq!(Tab::Grafana.step(-1), Tab::Logs);
        assert_eq!(Tab::Docs.step(1), Tab::Settings);
        // Past either end, the bar wraps.
        assert_eq!(Tab::Settings.step(1), Tab::Dashboard);
        assert_eq!(Tab::Dashboard.step(-1), Tab::Settings);
        assert_eq!(Tab::Logs.step(0), Tab::Logs);
        assert_eq!(Tab::Logs.step(6), Tab::Logs);
        assert_eq!(Tab::Logs.step(-7), Tab::Dashboard);
    }

    #[test]
    fn ids_link_each_tab_to_its_page() {
        for tab in Tab::ALL {
            assert_eq!(tab.slug(), tab.label().to_ascii_lowercase());
            assert_eq!(tab.button_id(), format!("tab-{}", tab.slug()));
            assert_eq!(tab.page_id(), format!("page-{}", tab.slug()));
        }
        assert_eq!(Tab::Grafana.button_id(), "tab-grafana");
        assert_eq!(Tab::Grafana.page_id(), "page-grafana");
        assert_eq!(Tab::Docs.button_id(), "tab-docs");
        assert_eq!(Tab::Docs.page_id(), "page-docs");
    }

    /// M3 §2.7: a page with an unsaved draft (Configure's config, the Settings and Node
    /// settings forms) stays mounted, so its draft survives a switch of tabs; every other page
    /// exists only while it is the one on screen.
    #[test]
    fn pages_with_drafts_stay_mounted_and_others_only_when_shown() {
        let every = [
            Tab::Overview,
            Tab::Dashboard,
            Tab::Logs,
            Tab::Grafana,
            Tab::Configure,
            Tab::Docs,
            Tab::NodeSettings,
            Tab::Settings,
        ];
        let kept: Vec<Tab> = every
            .into_iter()
            .filter(|tab| tab.stays_mounted())
            .collect();
        assert_eq!(kept, [Tab::Configure, Tab::NodeSettings, Tab::Settings]);
        for shown in every {
            for tab in every {
                assert_eq!(
                    tab.mounted(shown),
                    tab == shown || kept.contains(&tab),
                    "{tab:?} while {shown:?} is on screen"
                );
            }
        }
        assert!(
            !Tab::Grafana.mounted(Tab::Dashboard),
            "its frame goes with it"
        );
        assert!(Tab::Configure.mounted(Tab::Logs), "its draft stays");
    }

    #[test]
    fn shortcuts_map_digits_to_tabs() {
        assert_eq!(Tab::from_shortcut("1", "Digit1"), Some(Tab::Dashboard));
        assert_eq!(Tab::from_shortcut("3", "Digit3"), Some(Tab::Grafana));
        assert_eq!(Tab::from_shortcut("5", "Digit5"), Some(Tab::Docs));
        assert_eq!(Tab::from_shortcut("6", "Digit6"), Some(Tab::Settings));
        // Layouts where Ctrl changes the key: the code still names the digit.
        assert_eq!(Tab::from_shortcut("&", "Digit1"), Some(Tab::Dashboard));
        assert_eq!(Tab::from_shortcut("0", "Digit0"), None);
        assert_eq!(Tab::from_shortcut("7", "Digit7"), None);
        assert_eq!(Tab::from_shortcut("a", "KeyA"), None);
        assert_eq!(Tab::from_shortcut("Enter", "Enter"), None);
        assert_eq!(Tab::from_shortcut("1", "Numpad1"), Some(Tab::Dashboard));
    }

    #[test]
    fn badge_texts() {
        assert_eq!(Badge::Dot.text(), None);
        assert_eq!(Badge::Count(3).text(), Some("3".into()));
        assert_eq!(Badge::Dot.label(), "needs attention");
        assert_eq!(Badge::Count(1).label(), "1 new");
        assert_eq!(Badge::Count(12).label(), "12 new");
    }

    thread_local! {
        /// The tasks this thread spawned ([`TestTasks`]).
        static TASKS: std::cell::RefCell<Vec<any_spawner::PinnedLocalFuture<()>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// An executor for the effects of native tests: each thread keeps the tasks it spawned and
    /// polls them in [`run_tasks`], so tests on parallel threads do not see each other's.
    struct TestTasks;

    impl any_spawner::CustomExecutor for TestTasks {
        fn spawn(&self, task: any_spawner::PinnedFuture<()>) {
            TASKS.with_borrow_mut(|tasks| tasks.push(task));
        }

        fn spawn_local(&self, task: any_spawner::PinnedLocalFuture<()>) {
            TASKS.with_borrow_mut(|tasks| tasks.push(task));
        }

        fn poll_local(&self) {
            run_tasks();
        }
    }

    /// Makes [`TestTasks`] the executor, and drops what an earlier test on this thread left.
    fn test_tasks() {
        // `Err`: another test set it already, and every test sets this one.
        let _ = any_spawner::Executor::init_custom_executor(TestTasks);
        drop(TASKS.take());
    }

    /// Polls each of this thread's tasks a few times (an effect runs on the poll after the
    /// change that woke it; its first run on its first poll) and returns how many are left:
    /// an effect's task ends once the effect is disposed of.
    fn run_tasks() -> usize {
        use std::task::{Context, Waker};

        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..4 {
            let mut pending: Vec<_> = TASKS
                .take()
                .into_iter()
                .filter_map(|mut task| {
                    task.as_mut()
                        .poll(&mut context)
                        .is_pending()
                        .then_some(task)
                })
                .collect();
            // The tasks spawned while these were polled go after them.
            TASKS.with_borrow_mut(|spawned| {
                pending.append(spawned);
                *spawned = pending;
            });
        }
        TASKS.with_borrow(Vec::len)
    }

    /// The shell's state as `App` makes it before the backend's list arrives: the placeholder
    /// for the first node, selected, and none of the backend's values.
    fn shell_state(now: SystemTime) -> AppState {
        let placeholder = NodeState::new_at(node_state::placeholder(), now);
        AppState {
            tab: RwSignal::new(Tab::Dashboard),
            docs_section: RwSignal::new(DocsSection::Book),
            nodes: RwSignal::new(vec![placeholder]),
            nodes_loaded: RwSignal::new(false),
            default_data_dir: RwSignal::new(None),
            selected: RwSignal::new(placeholder),
            network: RwSignal::new(Network::Mainnet),
            settings: RwSignal::new(None),
            resolved_dark: RwSignal::new(true),
            preview_theme: RwSignal::new(None),
            now: RwSignal::new(now),
            shown: RwSignal::new(true),
            backend_error: RwSignal::new(None),
            update: RwSignal::new(None),
            update_health: RwSignal::new(None),
            log_filter_request: RwSignal::new(None),
            machine: RwSignal::new(None),
            machine_history: RwSignal::new(MachineHistory::default()),
            memory_carrier: Memo::new(|_| None),
            add_node: Callback::new(|()| {}),
            herds: RwSignal::new(Vec::new()),
        }
    }

    /// A Mainnet zebrad named after its id.
    fn node_info(id: &str) -> NodeInfo {
        NodeInfo {
            id: NodeId::new(id).expect("the tests' ids are valid slugs"),
            name: id.to_owned(),
            ..node_state::placeholder()
        }
    }

    /// The tip `height`, answered at `at`.
    fn tip(height: u64, at: SystemTime) -> NodeStats {
        NodeStats {
            height,
            estimated_height: 3_000_000,
            best: None,
            verification_progress: 0.5,
            peers: 8,
            mempool_transactions: 0,
            chain: "main".into(),
            zebrad_version: "7.3.0".into(),
            warning: None,
            ready: None,
            eos: None,
            updated_at: at,
        }
    }

    /// The node with `id` in the shell's list.
    fn listed(state: AppState, id: &str) -> NodeState {
        let id = NodeId::new(id).expect("the tests' ids are valid slugs");
        state
            .find(&id)
            .expect("the test applied a list with that node")
    }

    /// Bugs-deferred row 11 (seeds 27 and 31): a removed node's state was made outside any
    /// owner and never disposed of, so each removal kept the node's histories, log, analysis
    /// and its config effect for the rest of the session. The node's state, its effect and
    /// the reads made for it now live under an owner of its own, which the list disposes of.
    #[test]
    fn a_removed_nodes_state_is_disposed() {
        use launcher_types::{LogLevel, LogStream};

        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            let state = shell_state(at(0));
            state.apply_nodes_at(
                vec![node_info("zebrad-mainnet"), node_info("zebrad-mainnet-2")],
                at(1),
                |_, _| {},
            );
            let (a, b) = (
                listed(state, "zebrad-mainnet"),
                listed(state, "zebrad-mainnet-2"),
            );
            assert_eq!(run_tasks(), 2, "each node's config effect runs");
            b.record_stats(Some(tip(100, at(2))));
            b.record_logs_at(
                vec![LogLine {
                    seq: 0,
                    stream: LogStream::Stdout,
                    timestamp: None,
                    level: Some(LogLevel::Warn),
                    spans: None,
                    target: None,
                    message: "a warning".into(),
                    dropped: None,
                }],
                false,
                at(3),
            );
            state.selected.set(b);

            state.apply_nodes_at(vec![node_info("zebrad-mainnet")], at(4), |_, _| {});

            assert_eq!(state.nodes.get_untracked(), [a]);
            assert_eq!(
                state.selected.get_untracked(),
                a,
                "the selection moved first"
            );
            assert!(b.history.try_with_untracked(|_| ()).is_none());
            assert!(b.logs.try_with_untracked(|_| ()).is_none());
            assert!(b.insights.try_with_untracked(|_| ()).is_none());
            assert!(b.config_changed.try_get_untracked().is_none());
            assert_eq!(run_tasks(), 1, "b's config effect ended with it");
            assert!(a.history.try_with_untracked(|_| ()).is_some());

            // A batch sent before b's subscription ended lands now, with a gap marker: it is
            // dropped, and asks for no gap's lines (that read b's id, which panics now).
            state.record_logs_at(b, vec![LogLine::gap_marker(5, 20)], at(5));
            assert_eq!(run_tasks(), 1);
        });
    }

    /// The snapshot reads still out for a node that leaves the list end with it: an answer
    /// that lands later applies nothing (applying it reads the node's disposed state, which
    /// panics, and in wasm stops the whole UI). In the mock each read sleeps 50 ms; follow
    /// mode (D1) will let the backend remove a node on its own.
    #[test]
    fn a_removed_nodes_snapshot_reads_end_with_it() {
        use std::{
            cell::{Cell, RefCell},
            rc::Rc,
            task::Poll,
        };

        /// Where the test puts a read's answer.
        type Answer = Rc<Cell<Option<Snapshot>>>;

        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            // Each node's read answers once the test puts its answer in.
            let answers: Rc<RefCell<Vec<Answer>>> = Rc::default();
            let fetch = {
                let answers = answers.clone();
                move |state: AppState, node: NodeState| {
                    let answer: Answer = Rc::default();
                    answers.borrow_mut().push(answer.clone());
                    let read: SnapshotRead = (
                        "Reading node stats",
                        Box::pin(std::future::poll_fn(move |_| match answer.take() {
                            Some(snapshot) => Poll::Ready(Ok(snapshot)),
                            None => Poll::Pending,
                        })),
                    );
                    read_snapshots(state, node, [read]);
                }
            };
            let state = shell_state(at(0));
            state.apply_nodes_at(
                vec![node_info("zebrad-mainnet"), node_info("zebrad-mainnet-2")],
                at(1),
                &fetch,
            );
            let (a, b) = (
                listed(state, "zebrad-mainnet"),
                listed(state, "zebrad-mainnet-2"),
            );
            let (answer_a, answer_b) = {
                let answers = answers.borrow();
                (answers[0].clone(), answers[1].clone())
            };
            assert_eq!(run_tasks(), 4, "each node's effect and its read");

            answer_a.set(Some(Snapshot::Stats(Some(tip(100, at(2))))));
            assert_eq!(run_tasks(), 3, "a's read ended with its answer");
            assert_eq!(
                a.stats
                    .with_untracked(|stats| stats.as_ref().map(|stats| stats.height)),
                Some(100),
                "a's answer was applied"
            );

            state.apply_nodes_at(vec![node_info("zebrad-mainnet")], at(3), &fetch);
            assert_eq!(
                run_tasks(),
                1,
                "b's read ended with b, and so did its effect"
            );

            // b's answer lands after b left: there is no task left to apply it.
            answer_b.set(Some(Snapshot::Stats(Some(tip(200, at(4))))));
            assert_eq!(run_tasks(), 1);
            assert!(b.is_disposed());
            assert_eq!(
                a.stats
                    .with_untracked(|stats| stats.as_ref().map(|stats| stats.height)),
                Some(100)
            );
        });
    }

    /// A Leptos `on:` handler runs under its view's owner (tachys records the current owner
    /// when it builds the handler), so a list applied there makes a new node while that owner
    /// is current. The node's owner is a root of its own: the view's cleanup (a dialog that
    /// closes, a page that renders again) does not take the node, which only goes when the
    /// list drops it ([`NodeState::dispose`]).
    #[test]
    fn a_node_added_under_a_views_owner_outlives_the_view() {
        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            let state = shell_state(at(0));
            let view = Owner::new();
            view.with(|| {
                state.apply_nodes_at(
                    vec![node_info("zebrad-mainnet"), node_info("zebrad-mainnet-2")],
                    at(1),
                    |_, _| {},
                );
            });
            let b = listed(state, "zebrad-mainnet-2");
            assert_eq!(run_tasks(), 2, "each node's config effect runs");

            view.cleanup();

            assert!(!b.is_disposed());
            assert!(b.history.try_with_untracked(|_| ()).is_some());
            assert_eq!(run_tasks(), 2, "b's config effect lives on");
            b.record_stats(Some(tip(100, at(2))));
            assert_eq!(
                b.history
                    .with_untracked(|history| history.latest().map(|sample| sample.height)),
                Some(100)
            );
        });
    }

    /// A node that stays in the list keeps its state and its effect, whatever leaves or comes,
    /// and so does the node whose id the first run changed, which keeps its place.
    #[test]
    fn a_kept_nodes_state_survives_a_list_change() {
        let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            let state = shell_state(at(0));
            state.apply_nodes_at(
                vec![node_info("zebrad-mainnet"), node_info("zebrad-mainnet-2")],
                at(1),
                |_, _| {},
            );
            let a = listed(state, "zebrad-mainnet");
            a.record_stats(Some(tip(100, at(2))));
            assert_eq!(run_tasks(), 2);

            // The other node leaves; the first run gives the node its network's id; a new
            // node comes before it.
            state.apply_nodes_at(vec![node_info("zebrad-mainnet")], at(3), |_, _| {});
            state.apply_nodes_at(vec![node_info("zebrad-testnet")], at(4), |_, _| {});
            state.apply_nodes_at(
                vec![node_info("zebrad-mainnet-3"), node_info("zebrad-testnet")],
                at(5),
                |_, _| {},
            );

            assert_eq!(listed(state, "zebrad-testnet"), a);
            assert_eq!(
                a.history
                    .with_untracked(|history| history.latest().map(|sample| sample.height)),
                Some(100)
            );
            assert_eq!(
                run_tasks(),
                2,
                "the kept node's effect and the new node's; the other's ended"
            );
        });
    }
}
