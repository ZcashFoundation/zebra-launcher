//! The launcher settings form, plus the data directory, diagnostics and "Delete node data".
//! Save reads the settings again and sends `set_settings` them with the launcher fields the user
//! changed since the form was filled, so it does not undo a change made elsewhere meanwhile (the
//! Grafana tab's URL, another website tab). With one node the form also holds that node's start at launch, stop grace period
//! and network, as it did when they were the launcher's, and Save sends those the user changed
//! to `update_node`; its data folder changes through `choose_data_dir` right away. With several
//! nodes those fields are each node's and leave this page.

use std::net::SocketAddr;

use launcher_types::{
    Network, NodeId, NodeInfo, NodeUpdate, OpenTarget, PerfSettings, Phase, STOP_GRACE_SECS,
    Settings, Theme,
    alerts::{AlertSettings, MAX_URL_LEN, WebhookFormat, is_webhook_url},
    is_loopback_http_url,
    map::CrawlLayer,
    peers::{PEERS_EVERY, PeerSetKind, PeersQuery},
    status::Mode,
};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api::{self, ApiResult},
    app::{AppState, Tab},
    backend,
    clipboard::copy_to_clipboard,
    components::{
        icons::warning_icon, outcome_note::OutcomeNote, radio_choice::RadioChoice, rows::Rows,
        transient::Transient, typed_confirm::TypedConfirm, update_mode_choice::UpdateModeChoice,
        updates::UpdateStatus,
    },
    format::{bytes, data_change_allowed, is_low_space, state_dir},
    node_state::NodeState,
    pages::{dashboard::ask_while, peers::cost_line},
    theme::theme_text,
};

/// The appearance radios, in order.
const THEMES: [Theme; 3] = [Theme::System, Theme::Light, Theme::Dark];

/// The word to type before node data is deleted, here and in the first-run wizard.
pub(crate) const DELETE_WORD: &str = "delete";

/// The status server's address the form offers when it is turned on: `zeal-headless`'s
/// (`launcher_core::http::DEFAULT_ADDR`).
const STATUS_ADDR: &str = "127.0.0.1:9900";

/// Form fields that are typed as text, with the status server's switch, validated on Save.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TextFields {
    grafana_url: String,
    stop_grace_secs: String,
    webhook_url: String,
    heartbeat_url: String,
    status_on: bool,
    status_addr: String,
}

impl TextFields {
    fn from_stored(settings: &Settings, node: &NodeChoices) -> Self {
        let addr = settings.status_addr.as_ref().map(SocketAddr::to_string);
        Self {
            grafana_url: settings.grafana_url.clone().unwrap_or_default(),
            stop_grace_secs: node.stop_grace_secs.to_string(),
            webhook_url: settings.alerts.webhook_url.clone().unwrap_or_default(),
            heartbeat_url: settings.alerts.heartbeat_url.clone().unwrap_or_default(),
            status_on: addr.is_some(),
            status_addr: addr.unwrap_or_else(|| STATUS_ADDR.to_owned()),
        }
    }
}

/// `draft` with the launcher's text fields read into it, or the first one's error.
fn edited(draft: &Settings, fields: &TextFields) -> Result<Settings, String> {
    let mut settings = draft.clone();
    settings.grafana_url = parse_grafana_url(&fields.grafana_url)?;
    settings.alerts.webhook_url = parse_alert_url(&fields.webhook_url)?;
    settings.alerts.heartbeat_url = parse_alert_url(&fields.heartbeat_url)?;
    settings.status_addr = parse_status_addr(fields.status_on, &fields.status_addr)?;
    Ok(settings)
}

/// The UNREACHABLE box's text in `mode`, with that mode's default ([`AlertSettings::for_mode`]).
fn unreachable_label(mode: Mode) -> &'static str {
    if AlertSettings::for_mode(mode).unreachable {
        "Send UNREACHABLE too: on by default on a server, which should take inbound peers"
    } else {
        "Send UNREACHABLE too: off by default, as a computer behind NAT gets no inbound peers"
    }
}

/// Checks a webhook or heartbeat URL field. Empty means none; anything else must pass the rule
/// `set_settings` also enforces, [`is_webhook_url`].
fn parse_alert_url(input: &str) -> Result<Option<String>, String> {
    let url = input.trim();
    match url.is_empty() || is_webhook_url(url) {
        true => Ok((!url.is_empty()).then(|| url.to_owned())),
        false => Err(format!(
            "Use an http:// or https:// URL of at most {} KiB.",
            MAX_URL_LEN / 1024
        )),
    }
}

/// Checks the status server's address while it is turned `on`.
fn parse_status_addr(on: bool, input: &str) -> Result<Option<SocketAddr>, String> {
    let addr = input
        .trim()
        .parse()
        .map_err(|_| format!("Enter an IP address and a port, such as {STATUS_ADDR}."));
    on.then_some(addr).transpose()
}

/// The node's settings the form edits while the backend runs one node: what its Behaviour and
/// Node sections showed when they were the launcher's.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NodeChoices {
    autostart: bool,
    network: Network,
    stop_grace_secs: u64,
}

impl NodeChoices {
    fn of(info: &NodeInfo) -> Self {
        Self {
            autostart: info.autostart,
            network: info.network,
            stop_grace_secs: info.stop_grace_secs,
        }
    }

    /// What `update_node` changes to make `stored` read as `self`; `None` when nothing does.
    fn update(&self, stored: &NodeChoices) -> Option<NodeUpdate> {
        let update = NodeUpdate {
            autostart: (self.autostart != stored.autostart).then_some(self.autostart),
            network: (self.network != stored.network).then_some(self.network),
            stop_grace_secs: (self.stop_grace_secs != stored.stop_grace_secs)
                .then_some(self.stop_grace_secs),
            ..NodeUpdate::default()
        };
        (update != NodeUpdate::default()).then_some(update)
    }
}

/// What Save sends to `update_node` for the selected node `selected`, stored as `stored`,
/// when the form's node fields read `edited` and were filled from `base` (a node's id and
/// choices then), and are `shown` (one node): the fields the user changed since the form was
/// filled that still change something. Nothing while the fields are hidden (several nodes keep
/// them on each node's own page) or were filled from another node, as they are until
/// [`refill`] fills them from the node picked since. A change made elsewhere does not refill
/// the form over a pending edit, so a field the user did not touch may hold an older value.
fn node_update_to_send(
    shown: bool,
    base: Option<&(NodeId, NodeChoices)>,
    edited: &NodeChoices,
    selected: &NodeId,
    stored: &NodeChoices,
) -> Option<NodeUpdate> {
    let (base_id, base) = base?;
    if !shown || base_id != selected {
        return None;
    }
    let edits = edited.update(base)?;
    let changes = edited.update(stored)?;
    let update = NodeUpdate {
        autostart: edits.autostart.and(changes.autostart),
        network: edits.network.and(changes.network),
        stop_grace_secs: edits.stop_grace_secs.and(changes.stop_grace_secs),
        ..NodeUpdate::default()
    };
    (update != NodeUpdate::default()).then_some(update)
}

/// What Save sends to `set_settings` when the form's launcher fields read `edited` and were
/// filled from `base`: the settings stored now (`stored`) with the fields the user changed
/// since the form was filled; nothing when that changes nothing. A change made elsewhere (the
/// Grafana tab's "Use this", another window) does not refill the form over a pending edit, so
/// a field the user did not touch may hold an older value, and sending it would undo that
/// change.
fn settings_to_send(base: &Settings, edited: &Settings, stored: &Settings) -> Option<Settings> {
    fn pick<T: Clone + PartialEq>(edited: &T, base: &T, stored: &T) -> T {
        if edited != base { edited } else { stored }.clone()
    }
    // Each field is named, so a new one must say here whether Save sends it.
    let Settings {
        schema_version: _,
        update_mode,
        close_to_tray,
        grafana_url,
        first_run_done: _,
        theme,
        alerts:
            AlertSettings {
                webhook_url,
                webhook_format,
                heartbeat_url,
                digest,
                unreachable,
            },
        status_addr,
        perf,
        crawl_network,
    } = edited;
    let (was, now) = (&base.alerts, &stored.alerts);
    let send = Settings {
        update_mode: pick(update_mode, &base.update_mode, &stored.update_mode),
        close_to_tray: pick(close_to_tray, &base.close_to_tray, &stored.close_to_tray),
        grafana_url: pick(grafana_url, &base.grafana_url, &stored.grafana_url),
        theme: pick(theme, &base.theme, &stored.theme),
        alerts: AlertSettings {
            webhook_url: pick(webhook_url, &was.webhook_url, &now.webhook_url),
            webhook_format: pick(webhook_format, &was.webhook_format, &now.webhook_format),
            heartbeat_url: pick(heartbeat_url, &was.heartbeat_url, &now.heartbeat_url),
            digest: pick(digest, &was.digest, &now.digest),
            unreachable: pick(unreachable, &was.unreachable, &now.unreachable),
        },
        status_addr: pick(status_addr, &base.status_addr, &stored.status_addr),
        crawl_network: pick(crawl_network, &base.crawl_network, &stored.crawl_network),
        // The baseline is the Performance page's.
        perf: PerfSettings {
            enabled: pick(&perf.enabled, &base.perf.enabled, &stored.perf.enabled),
            ..stored.perf.clone()
        },
        ..stored.clone()
    };
    (send != *stored).then_some(send)
}

/// Saves the form's launcher fields `edited`, filled from `base`, over the settings stored now,
/// read again first (`get`), and returns them as stored (`set`'s answer). The copy the page
/// holds is older: a website tab is not told of another tab's Save, a Performance baseline or a
/// reload's headless.toml, and sending that copy's untouched fields would undo them, or be
/// refused as headless.toml's keys. Without a `base`, `edited` is sent whole.
async fn save_settings<G, S>(
    base: Option<Settings>,
    edited: Settings,
    get: impl FnOnce() -> G,
    set: impl FnOnce(Settings) -> S,
) -> ApiResult<Settings>
where
    G: Future<Output = ApiResult<Settings>>,
    S: Future<Output = ApiResult<Settings>>,
{
    let Some(base) = base else {
        return set(edited).await;
    };
    let stored = get().await?;
    match settings_to_send(&base, &edited, &stored) {
        Some(send) => set(send).await,
        None => Ok(stored),
    }
}

/// The node the form's node fields are for (the selected one) and whether they are shown (one
/// node).
#[derive(Clone, Debug, PartialEq, Eq)]
struct NodeFieldsFor {
    id: NodeId,
    shown: bool,
}

/// What the form fills again from what is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refill {
    Nothing,
    /// The node fields only, keeping the user's edits to the launcher's.
    Node,
    All,
}

/// What the form fills again when what it shows changes elsewhere (the first-run flow, another
/// window, the node picked in the sidebar): all of it while the user has not edited it
/// (`untouched`). Otherwise the node fields, when they are now for another node than `before`
/// or were shown or hidden since: they belong to the node, not to a pending launcher edit, and
/// left as they were they would show another node's values, which Save does not send.
fn refill(untouched: bool, before: Option<&NodeFieldsFor>, now: &NodeFieldsFor) -> Refill {
    if untouched {
        Refill::All
    } else if before != Some(now) {
        Refill::Node
    } else {
        Refill::Nothing
    }
}

/// Checks the stop grace field against the range the backend accepts, [`STOP_GRACE_SECS`].
fn parse_stop_grace(text: &str) -> Result<u64, String> {
    match text.trim().parse::<u64>() {
        Ok(secs) if STOP_GRACE_SECS.contains(&secs) => Ok(secs),
        _ => Err(format!(
            "Enter a whole number of seconds from {} to {}.",
            STOP_GRACE_SECS.start(),
            STOP_GRACE_SECS.end()
        )),
    }
}

/// Checks the Grafana URL field. Empty means "no dashboard"; anything else must pass the rule
/// the backend also enforces, [`is_loopback_http_url`], which mirrors the CSP's `frame-src`.
fn parse_grafana_url(input: &str) -> Result<Option<String>, String> {
    let url = input.trim();
    if url.is_empty() {
        Ok(None)
    } else if is_loopback_http_url(url) {
        Ok(Some(url.to_owned()))
    } else {
        Err(
            "Grafana must run on this computer: use http://127.0.0.1 or http://localhost, \
             with an optional port and path."
                .into(),
        )
    }
}

/// True when the form differs from what is stored (`stored` and the node's `stored_node`): a
/// choice in `draft` or `node_draft`, or a text field that reads differently. A text that does
/// not parse differs whatever is stored, even where its parsed value would read as the stored
/// one (a bad URL where none is stored): the user typed something the form will not save, so
/// Revert is offered and a change made elsewhere does not refill the form over it.
fn draft_differs(
    stored: &Settings,
    stored_node: &NodeChoices,
    draft: &Settings,
    node_draft: &NodeChoices,
    fields: &TextFields,
) -> bool {
    let (Ok(edited), Ok(stop_grace_secs)) = (
        edited(draft, fields),
        parse_stop_grace(&fields.stop_grace_secs),
    ) else {
        return true;
    };
    let edited_node = NodeChoices {
        stop_grace_secs,
        ..node_draft.clone()
    };
    edited != *stored || edited_node != *stored_node
}

/// "212.4 GB free", or a note that it is unknown: the data folder row here and the wizard's
/// data step.
pub(crate) fn free_space_text(free: Option<u64>) -> String {
    match free {
        Some(free) => format!("{} free", bytes(free)),
        None => "free space unknown".to_owned(),
    }
}

/// Save's note, from the launcher settings' save (`saved`) and then the node's choices'
/// (`node_saved`, `None` when none were sent): a node change refused after the launcher
/// settings were stored says those were saved.
fn save_note(
    saved: Result<(), String>,
    node_saved: Option<Result<(), String>>,
) -> Result<String, String> {
    match (saved, node_saved) {
        (Err(error), _) => Err(format!("Could not save: {error}")),
        (Ok(()), Some(Err(error))) => Err(format!(
            "Saved the launcher settings, but not the node's: {error}"
        )),
        (Ok(()), _) => Ok("Saved.".to_owned()),
    }
}

/// The note after the data folder was changed: the free space there, with the warning when
/// Mainnet would not fit.
fn data_dir_saved_text(free: Option<u64>) -> String {
    let mut text = match free {
        Some(free) => format!("Saved. {} free there.", bytes(free)),
        None => "Saved. The free space there could not be read.".to_owned(),
    };
    if is_low_space(free) {
        text.push_str(" Mainnet needs hundreds of GB; this drive may fill up.");
    }
    text
}

/// A change in flight on this page. Only one runs at a time: a Save that changes the node's
/// network, a data folder change and a node data deletion each hold the node's data permit
/// (and the first two its config permit) in the backend, so one started beside another would
/// be refused as busy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mutation {
    Save,
    DataDir,
    DeleteNodeData,
}

/// The Network crawling setting's text (docs/MAP.md#network-crawling), for the networks it would
/// crawl now of those the own nodes run on (`running`): Mainnet, once a node runs there.
fn crawl_text(running: &[Network]) -> String {
    let on = match running.contains(&Network::Mainnet) {
        true => "On Mainnet",
        false => "On Mainnet, once one of your nodes runs there",
    };
    format!(
        "Zeal connects to other Zcash nodes to find the reachable ones, and to hear which node \
         announces each new block first. It answers their pings, relays nothing, and keeps the \
         results in memory only. {on}: up to 4 short connections at a time, and up to 8 long \
         ones per network. Typically about 10–15 MB a day per network, and never more than \
         100 MB a day in all. Every reachable Zcash node, about 100–400 per network, sees this \
         computer's public IP at least every 6 hours, labelled /Zeal:{}/, and can follow it \
         when it moves. While Zeal holds a connection to a node, your nodes on this IP cannot \
         connect to it, and an operator who blocks Zeal also blocks your nodes on this IP.",
        env!("CARGO_PKG_VERSION")
    )
}

#[component]
pub fn SettingsPage() -> impl IntoView {
    let state = AppState::get();
    let draft = RwSignal::new(None::<Settings>);
    // The settings `draft` was filled from: Save sends only the launcher fields edited since.
    let settings_base = RwSignal::new(None::<Settings>);
    let node_draft = RwSignal::new(None::<NodeChoices>);
    // The node `node_draft` was filled from, with its choices then: Save sends only the
    // fields edited since, and only to that node.
    let node_base = RwSignal::new(None::<(NodeId, NodeChoices)>);
    let fields = RwSignal::new(TextFields::default());
    let busy = RwSignal::new(None::<Mutation>);
    let saving = move || busy.get() == Some(Mutation::Save);
    // The outcome of Save, or why it is refused; the next edit clears it.
    let outcome = Transient::<Result<String, String>>::new();
    // The node the form's node fields are about, as stored: the selected one, which with one
    // node is the only one.
    let stored_node = Memo::new(move |_| {
        state
            .nodes_loaded
            .get()
            .then(|| state.node().info.with(NodeChoices::of))
    });
    // Which node the node fields are for, by id (the first run can change it), and whether
    // they are shown.
    let node_fields_for = Memo::new(move |_| NodeFieldsFor {
        id: state.node().info.with(|info| info.id.clone()),
        shown: !state.herd(),
    });

    // Fills the node fields from the selected node.
    let reset_node = move || {
        let node = stored_node.get_untracked();
        let grace = node
            .as_ref()
            .map(|node| node.stop_grace_secs.to_string())
            .unwrap_or_default();
        fields.update(|fields| fields.stop_grace_secs = grace);
        let id = state.node_untracked().id();
        node_base.set(node.clone().map(|node| (id, node)));
        node_draft.set(node);
    };
    let reset = move || {
        let loaded = state.settings.get_untracked();
        let node = stored_node.get_untracked();
        fields.set(match (&loaded, &node) {
            (Some(loaded), Some(node)) => TextFields::from_stored(loaded, node),
            _ => TextFields::default(),
        });
        settings_base.set(loaded.clone());
        draft.set(loaded);
        reset_node();
    };
    // Fill the form when the settings and the node arrive, and again when they change
    // elsewhere (the first-run flow, another window) while the form is not edited; fill the
    // node fields again when another node is picked or they are shown or hidden ([`refill`]).
    // The data folder is not a form field, so it does not count as an edit.
    Effect::new(
        move |previous: Option<(Option<Settings>, Option<NodeChoices>, NodeFieldsFor)>| {
            let loaded = state.settings.get();
            let node = stored_node.get();
            let node_for = node_fields_for.get();
            let untouched = match &previous {
                Some((Some(previous), Some(previous_node), _)) => draft.with_untracked(|draft| {
                    node_draft.with_untracked(|node_draft| match (draft, node_draft) {
                        (Some(draft), Some(node_draft)) => !fields.with_untracked(|fields| {
                            draft_differs(previous, previous_node, draft, node_draft, fields)
                        }),
                        _ => true,
                    })
                }),
                _ => true,
            };
            if loaded.is_some() && node.is_some() {
                match refill(
                    untouched,
                    previous.as_ref().map(|(_, _, before)| before),
                    &node_for,
                ) {
                    Refill::All => reset(),
                    Refill::Node => reset_node(),
                    Refill::Nothing => {}
                }
            }
            (loaded, node, node_for)
        },
    );

    // The Appearance choice shows at once: the shell's theme effect reads the draft's theme
    // while it differs from the stored one. Save stores it; Revert puts the draft back.
    Effect::new(move |_| {
        let chosen = draft.with(|d| d.as_ref().map(|d| d.theme));
        let stored = state.settings.with(|s| s.as_ref().map(|s| s.theme));
        state
            .preview_theme
            .set(chosen.filter(|chosen| Some(*chosen) != stored));
    });

    let grafana_error =
        Memo::new(move |_| fields.with(|f| parse_grafana_url(&f.grafana_url).err()));
    let grace_error =
        Memo::new(move |_| fields.with(|f| parse_stop_grace(&f.stop_grace_secs).err()));
    let refused = Memo::new(move |_| {
        let refused = |draft: &Settings| fields.with(|f| edited(draft, f).is_err());
        draft.with(|draft| draft.as_ref().is_some_and(refused))
    });
    // Save and Revert are offered while the form differs from what is stored.
    let dirty = move || {
        draft.with(|draft| {
            node_draft.with(|node_draft| {
                let (Some(draft), Some(node_draft)) = (draft, node_draft) else {
                    return false;
                };
                state.settings.with(|stored| {
                    stored_node.with(|stored_node| match (stored, stored_node) {
                        (Some(stored), Some(stored_node)) => fields.with(|fields| {
                            draft_differs(stored, stored_node, draft, node_draft, fields)
                        }),
                        _ => true,
                    })
                })
            })
        })
    };

    let save = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        // Enter in a field submits the form, which a website viewer has no Save for.
        if busy.get_untracked().is_some() || !backend::can_write() {
            return;
        }
        let (Some(draft), Some(node_choices)) = (draft.get_untracked(), node_draft.get_untracked())
        else {
            return;
        };
        let f = fields.get_untracked();
        let (settings, stop_grace_secs) =
            match (edited(&draft, &f), parse_stop_grace(&f.stop_grace_secs)) {
                (Ok(settings), Ok(secs)) => (settings, secs),
                _ => {
                    outcome.report(Err("Fix the highlighted fields first.".into()));
                    return;
                }
            };
        let edited_node = NodeChoices {
            stop_grace_secs,
            ..node_choices
        };
        let base = settings_base.get_untracked();
        let node = state.node_untracked();
        // Read before the await: a poll can drop the node meanwhile, and reading a dropped
        // node's state aborts the UI.
        let id = node.id();
        let shown = state.nodes.with_untracked(|nodes| nodes.len() <= 1);
        let node_update = stored_node.get_untracked().and_then(|stored_node| {
            node_base.with_untracked(|base| {
                node_update_to_send(shown, base.as_ref(), &edited_node, &id, &stored_node)
            })
        });
        busy.set(Some(Mutation::Save));
        outcome.clear();
        spawn_local(async move {
            let saved = save_settings(base, settings, api::get_settings, api::set_settings).await;
            let saved = saved
                .map(|stored| state.settings.set(Some(stored)))
                .map_err(|error| error.to_string());
            let node_saved = match (&saved, node_update) {
                (Ok(()), Some(update)) => Some(
                    api::update_node(&id, update)
                        .await
                        .map(|info| {
                            node.info.set(info);
                            state.refresh_nodes();
                        })
                        .map_err(|error| error.to_string()),
                ),
                _ => None,
            };
            let partial = matches!(node_saved, Some(Err(_)));
            match save_note(saved, node_saved) {
                Ok(note) => {
                    reset();
                    outcome.report(Ok(note));
                }
                Err(note) => {
                    // The launcher settings are stored: the next Save sends only what still
                    // differs from them, and the node fields keep the user's choice.
                    if partial {
                        settings_base.set(state.settings.get_untracked());
                    }
                    outcome.report(Err(note));
                }
            }
            busy.set(None);
        });
    };

    let update = move |change: fn(&mut Settings, bool), value: bool| {
        draft.update(|draft| {
            if let Some(draft) = draft {
                change(draft, value);
            }
        });
        outcome.clear();
    };
    let read = move |pick: fn(&Settings) -> bool| {
        move || draft.with(|draft| draft.as_ref().is_some_and(pick))
    };
    let update_node = move |change: fn(&mut NodeChoices, bool), value: bool| {
        node_draft.update(|draft| {
            if let Some(draft) = draft {
                change(draft, value);
            }
        });
        outcome.clear();
    };
    // With several nodes, a node's own settings are on its pages, not here.
    let one_node = move || !state.herd();
    // A running node keeps the network it started on, as it keeps its data folder.
    let network_open = data_change_open(state);
    let (nodes, settings) = (state.nodes, state.settings);
    let running = move || {
        let runs = |node: &&NodeState| node.status.with(|status| status.phase == Phase::Running);
        let network = |node: &NodeState| node.info.with(|info| info.network);
        nodes.with(|nodes| nodes.iter().filter(runs).map(network).collect::<Vec<_>>())
    };
    // While crawling is on and the page is shown, its cost once a minute, from the Mainnet map
    // that PeerWatch answers from memory: no node is asked.
    let crawl = RwSignal::new(None::<CrawlLayer>);
    let crawling = move || settings.with(|s| s.as_ref().is_some_and(|s| s.crawl_network));
    let shown = move || state.tab.get() == Tab::Settings && state.shown.get();
    let cost_wanted = Memo::new(move |_| (crawling() && shown()).then_some(()));
    let query = PeersQuery {
        network: Network::Mainnet,
        set: PeerSetKind::Connected,
        map: true,
    };
    let ask_cost = move |_: &()| {
        spawn_local(async move {
            let report = api::get_peers(query).await.ok();
            _ = crawl.try_set(report.and_then(|report| report.map?.crawl));
        })
    };
    ask_while(cost_wanted, PEERS_EVERY, ask_cost, ask_cost);
    let cost = move || Some(cost_line(&crawl.get().filter(|_| crawling())?));
    // The website never serves the alert URLs (docs/WEB.md): their fields give way to the
    // first digits of the webhook's sha256, which the status document carries. It is read each
    // time the page comes on screen, as a reload may change it; `None` until read.
    let web = backend::is_web();
    let hook = RwSignal::new(None::<Option<String>>);
    Effect::new(move |_| {
        if web && shown() {
            spawn_local(async move {
                let doc = api::get_status_doc(false).await.ok();
                hook.try_set(doc.map(|doc| doc.zeal.webhook.map(|webhook| webhook.url_hash)));
            });
        }
    });
    let hook_line = move || match hook.get() {
        Some(Some(hash)) => format!("The server has a webhook URL; its sha256 begins {hash}."),
        Some(None) => "The server has no webhook URL.".to_owned(),
        None => "The alert URLs are kept on the server.".to_owned(),
    };
    view! {
        <Show
            when=move || draft.with(Option::is_some) && node_draft.with(Option::is_some)
            fallback=|| view! { <p class="muted">"Loading settings…"</p> }
        >
            <form class="settings" on:submit=save>
                <h2>"Settings"</h2>

                {(!web).then(|| view! {
                    <fieldset>
                        <legend>"Updates"</legend>
                        <UpdateModeChoice
                            name="update-mode"
                            selected=Signal::derive(move || {
                                draft.with(|d| d.as_ref().map(|d| d.update_mode))
                            })
                            on_select=Callback::new(move |mode| {
                                draft.update(|d| {
                                    if let Some(d) = d {
                                        d.update_mode = mode;
                                    }
                                });
                                outcome.clear();
                            })
                        />
                        <UpdateStatus />
                    </fieldset>
                })}

                <fieldset disabled=!backend::can_write()>
                    <legend>"Behaviour"</legend>
                    {(!web).then(|| view! {
                        <label class="check">
                            <input
                                type="checkbox"
                                prop:checked=read(|s| s.close_to_tray)
                                on:change=move |event| {
                                    update(|s, v| s.close_to_tray = v, event_target_checked(&event))
                                }
                            />
                            "Keep running in the tray when the window is closed"
                        </label>
                    })}
                    <label class="check">
                        <input
                            type="checkbox"
                            prop:checked=read(|s| s.crawl_network)
                            on:change=move |event| {
                                update(|s, v| s.crawl_network = v, event_target_checked(&event))
                            }
                        />
                        "Network crawling"
                    </label>
                    <p class="muted">{move || crawl_text(&running())}</p>
                    <p class="muted">{cost}</p>
                    <label class="check">
                        <input
                            type="checkbox"
                            prop:checked=read(|s| s.perf.enabled)
                            on:change=move |event| {
                                update(|s, v| s.perf.enabled = v, event_target_checked(&event))
                            }
                        />
                        "Measure block arrival while 2 synced nodes share a network"
                    </label>
                    <Show when=one_node>
                    <label class="check">
                        <input
                            type="checkbox"
                            prop:checked=move || {
                                node_draft.with(|draft| draft.as_ref().is_some_and(|d| d.autostart))
                            }
                            on:change=move |event| {
                                update_node(|d, v| d.autostart = v, event_target_checked(&event))
                            }
                        />
                        "Start the node when the launcher opens"
                    </label>
                    <label class="field">
                        <span>"Stop grace period (seconds)"</span>
                        <input
                            type="number"
                            min=*STOP_GRACE_SECS.start()
                            max=*STOP_GRACE_SECS.end()
                            class:invalid=move || grace_error.get().is_some()
                            prop:value=move || fields.with(|f| f.stop_grace_secs.clone())
                            on:input=move |event| {
                                fields.update(|f| f.stop_grace_secs = event_target_value(&event));
                                outcome.clear();
                            }
                        />
                        <span class="muted">"How long zebrad gets to shut down before it is killed."</span>
                        {move || grace_error.get().map(|e| view! { <span class="error">{e}</span> })}
                    </label>
                    </Show>
                </fieldset>

                <fieldset disabled=!backend::can_write()>
                    <legend>"Appearance"</legend>
                    <RadioChoice
                        name="theme"
                        options=THEMES
                            .into_iter()
                            .map(|theme| {
                                let (label, explanation) = theme_text(theme);
                                (theme, label, explanation)
                            })
                            .collect()
                        selected=Signal::derive(move || draft.with(|d| d.as_ref().map(|d| d.theme)))
                        on_select=Callback::new(move |theme| {
                            draft.update(|d| {
                                if let Some(d) = d {
                                    d.theme = theme;
                                }
                            });
                            outcome.clear();
                        })
                        value=Theme::as_str
                    />
                </fieldset>

                <Show when=one_node>
                <fieldset disabled=!backend::can_write()>
                    <legend>"Node"</legend>
                    <label class="field">
                        <span>"Network"</span>
                        <select
                            disabled=move || !network_open()
                            prop:value=move || {
                                node_draft.with(|d| match d.as_ref().map(|d| d.network) {
                                    Some(Network::Testnet) => "testnet",
                                    _ => "mainnet",
                                })
                            }
                            on:change=move |event| {
                                let network = match event_target_value(&event).as_str() {
                                    "testnet" => Network::Testnet,
                                    _ => Network::Mainnet,
                                };
                                node_draft.update(|d| {
                                    if let Some(d) = d {
                                        d.network = network;
                                    }
                                });
                                outcome.clear();
                            }
                        >
                            <option value="mainnet">"Mainnet"</option>
                            <option value="testnet">"Testnet"</option>
                        </select>
                        {move || {
                            (!network_open())
                                .then(|| view! { <span class="muted">"Stop the node to change it."</span> })
                        }}
                    </label>
                    <DataDirRow busy />
                    <p class="muted cfg-settings-pointer">
                        "zebrad's own settings are on the Configure tab."
                    </p>
                </fieldset>
                </Show>

                <Nodes />

                {(!web).then(|| view! {
                    <fieldset>
                        <legend>"Metrics"</legend>
                        <label class="field">
                            <span>"Grafana dashboard URL"</span>
                            <input
                                type="url"
                                placeholder="http://127.0.0.1:3000/d/zebra-overview"
                                class:invalid=move || grafana_error.get().is_some()
                                prop:value=move || fields.with(|f| f.grafana_url.clone())
                                on:input=move |event| {
                                    fields.update(|f| f.grafana_url = event_target_value(&event));
                                    outcome.clear();
                                }
                            />
                            <span class="muted">
                                "Embedded in the Grafana tab. Only Grafana on this computer (http://127.0.0.1 or http://localhost, any port) can be embedded; leave empty and the tab explains how to set one up."
                            </span>
                            {move || grafana_error.get().map(|e| view! { <span class="error">{e}</span> })}
                        </label>
                    </fieldset>
                })}

                <fieldset disabled=!backend::can_write()>
                    <legend>"Alerts"</legend>
                    {web.then(|| view! { <p class="muted">{hook_line}</p> })}
                    {(!web).then(|| text_field(
                        ["Webhook URL", "https://hooks.slack.com/services/…", "Alerts are POSTed here (docs/ALERTS.md)."],
                        (fields, outcome),
                        |f| &f.webhook_url,
                        |f, url| f.webhook_url = url,
                        |f| parse_alert_url(&f.webhook_url).err(),
                    ))}
                    <label class="check">
                        <input type="checkbox" prop:checked=read(|s| s.alerts.webhook_format == WebhookFormat::Json)
                            on:change=move |event| update(|s, json| s.alerts.webhook_format = if json { WebhookFormat::Json } else { WebhookFormat::Text }, event_target_checked(&event)) />
                        "Send JSON ({\"zeal\",\"alert\"}) instead of text (Slack, Google Chat)"
                    </label>
                    {(!web).then(|| text_field(
                        ["Heartbeat URL", "https://…", "Asked every 5 minutes while the alerts work: a dead man's switch."],
                        (fields, outcome),
                        |f| &f.heartbeat_url,
                        |f, url| f.heartbeat_url = url,
                        |f| parse_alert_url(&f.heartbeat_url).err(),
                    ))}
                    <label class="check">
                        <input type="checkbox" prop:checked=read(|s| s.alerts.digest)
                            on:change=move |event| update(|s, v| s.alerts.digest = v, event_target_checked(&event)) />
                        "Send a daily digest of every node"
                    </label>
                    <label class="check">
                        <input type="checkbox" prop:checked=read(|s| s.alerts.unreachable)
                            on:change=move |event| update(|s, v| s.alerts.unreachable = v, event_target_checked(&event)) />
                        {unreachable_label(if web { Mode::Headless } else { Mode::Desktop })}
                    </label>
                    <label class="check">
                        <input type="checkbox" prop:checked=move || fields.with(|f| f.status_on)
                            on:change=move |event| {
                                fields.update(|f| f.status_on = event_target_checked(&event));
                                outcome.clear();
                            } />
                        "Serve the status document over HTTP"
                    </label>
                    <Show when=move || fields.with(|f| f.status_on)>
                        {text_field(
                            ["Status server address", STATUS_ADDR, "Read as Zeal starts. It has no authentication: keep it on 127.0.0.1."],
                            (fields, outcome),
                            |f| &f.status_addr,
                            |f, addr| f.status_addr = addr,
                            |f| parse_status_addr(true, &f.status_addr).err(),
                        )}
                    </Show>
                </fieldset>

                {backend::can_write().then(|| view! {
                    <div class="buttons">
                        <button
                            type="button"
                            disabled=move || busy.get().is_some() || !dirty()
                            on:click=move |_| {
                                reset();
                                outcome.clear();
                            }
                        >
                            "Revert"
                        </button>
                        <button
                            type="submit"
                            class="primary"
                            disabled=move || {
                                busy.get().is_some() || !dirty() || refused.get()
                                    || grace_error.get().is_some()
                            }
                        >
                            {move || if saving() { "Saving…" } else { "Save" }}
                        </button>
                        <OutcomeNote outcome=outcome.signal() />
                    </div>
                })}
            </form>
            <section class="settings">
                {(!web).then(|| view! { <Diagnostics /> })}
                <Show when=move || one_node() && backend::can_write()>
                    <DeleteNodeData busy />
                </Show>
                <About />
            </section>
        </Show>
    }
}

/// A text field of the form: `text` is its label, placeholder and hint; `get` and `set` reach
/// its value, and `error` says why it would be refused.
fn text_field(
    [label, placeholder, hint]: [&'static str; 3],
    (fields, outcome): (RwSignal<TextFields>, Transient<Result<String, String>>),
    get: fn(&TextFields) -> &String,
    set: fn(&mut TextFields, String),
    error: fn(&TextFields) -> Option<String>,
) -> impl IntoView {
    view! {
        <label class="field">
            <span>{label}</span>
            <input
                type="text"
                placeholder=placeholder
                class:invalid=move || fields.with(|f| error(f).is_some())
                prop:value=move || fields.with(|f| get(f).clone())
                on:input=move |event| {
                    fields.update(|f| set(f, event_target_value(&event)));
                    outcome.clear();
                }
            />
            <span class="muted">{hint}</span>
            {move || fields.with(error).map(|e| view! { <span class="error">{e}</span> })}
        </label>
    }
}

/// True while the backend accepts data changes for the selected node (stopped or failed).
fn data_change_open(state: AppState) -> impl Fn() -> bool + Copy {
    move || {
        state
            .node()
            .status
            .with(|status| data_change_allowed(&status.phase))
    }
}

/// Shows the free space read at `dir`.
fn take_free_space(
    dir_in_use: Memo<Option<String>>,
    free_in_use: RwSignal<Option<Option<u64>>>,
    dir: &str,
    free: Option<u64>,
) {
    // Unless the folder changed meanwhile, or the row went away: the task outlives it, and a
    // second node unmounts it while a read on a slow volume is still out.
    if dir_in_use.try_with_untracked(|current| current.as_deref() == Some(dir)) == Some(true) {
        free_in_use.try_set(Some(free));
    }
}

/// Reads the free space at the folder in use with `read` each time the row comes `on_screen`,
/// and while it is, when the folder changes or a deletion of the node data ends (`deleting`
/// goes false). Settings stays mounted ([`crate::app::Tab::stays_mounted`]): its first read,
/// while Zeal opens, would otherwise be its last, for days with the window in the tray. A new
/// folder's figure is unread until its read lands; the same folder's stays until the new one.
fn read_free_space(
    dir_in_use: Memo<Option<String>>,
    on_screen: Signal<bool>,
    deleting: Signal<bool>,
    free_in_use: RwSignal<Option<Option<u64>>>,
    read: impl Fn(String) + 'static,
) {
    Effect::new(move |read_for: Option<Option<String>>| {
        let dir = dir_in_use.get();
        if read_for.as_ref() != Some(&dir) {
            free_in_use.set(None);
        }
        if on_screen.get()
            && !deleting.get()
            && let Some(dir) = &dir
        {
            read(dir.clone());
        }
        dir
    });
}

/// The node's data folder, with "Change…" (folder picker, then `choose_data_dir`). It is saved
/// right away, not by the form's Save.
#[component]
fn DataDirRow(busy: RwSignal<Option<Mutation>>) -> impl IntoView {
    let state = AppState::get();
    let allowed = data_change_open(state);
    let outcome = Transient::<Result<String, String>>::new();
    // The free space at the folder in use, read (read-only) each time the page comes on screen
    // and while it is, when the folder changes or Delete node data ends ([`read_free_space`]).
    let dir_in_use = Memo::new(move |_| {
        state
            .nodes_loaded
            .get()
            .then(|| state.node().info.with(|info| info.data_dir.clone()))
    });
    let on_screen = Memo::new(move |_| state.tab.get() == Tab::Settings && state.shown.get());
    let deleting = Memo::new(move |_| busy.get() == Some(Mutation::DeleteNodeData));
    // `None` while unread; `Some(None)` when the backend could not tell.
    let free_in_use = RwSignal::new(None::<Option<u64>>);
    let read = move |dir: String| {
        spawn_local(async move {
            let free = api::free_space(dir.clone()).await.ok().flatten();
            take_free_space(dir_in_use, free_in_use, &dir, free);
        });
    };
    // The probe reads the server's disk, which a website viewer may not.
    if backend::can_write() {
        read_free_space(
            dir_in_use,
            on_screen.into(),
            deleting.into(),
            free_in_use,
            read,
        );
    }

    let change = move |_| {
        if busy.get_untracked().is_some() {
            return;
        }
        busy.set(Some(Mutation::DataDir));
        outcome.clear();
        let node = state.node_untracked();
        // Read before the picker's await, for the same reason as Save.
        let id = node.id();
        spawn_local(async move {
            // Nothing to say when the picker was cancelled.
            let saved = match api::pick_data_dir().await {
                Ok(None) => None,
                Ok(Some(path)) => Some(match api::choose_data_dir(&id, path).await {
                    Ok(choice) => {
                        node.info.set(choice.node);
                        Ok(data_dir_saved_text(choice.free_bytes))
                    }
                    Err(error) => Err(format!("Could not use that folder: {error}")),
                }),
                Err(error) => Some(Err(format!("Could not open the folder picker: {error}"))),
            };
            if let Some(saved) = saved {
                outcome.report(saved);
            }
            busy.set(None);
        });
    };

    view! {
        <div class="field">
            <span>"Data folder"</span>
            <code class="readonly">
                {move || {
                    state
                        .chosen_data_dir(state.node())
                        .unwrap_or_else(|| "default (the launcher's data folder)".into())
                }}
            </code>
            {move || {
                free_in_use
                    .get()
                    .filter(|_| outcome.get().is_none())
                    .map(free_space_view)
            }}
            {backend::can_write().then(|| view! {
                <div class="buttons">
                    <button
                        type="button"
                        disabled=move || busy.get().is_some() || !allowed()
                        on:click=change
                    >
                        "Change…"
                    </button>
                    <span class="muted">
                        {move || {
                            if allowed() {
                                "The chain state goes into its state folder. Changing it does not move the state already synced; that stays in the old folder until you delete it."
                            } else {
                                "Stop the node to change it."
                            }
                        }}
                    </span>
                </div>
            })}
            <OutcomeNote outcome=outcome.signal() />
        </div>
    }
}

/// The nodes Zeal runs, with "Add a node…": with one node, the way to a second one, since the
/// sidebar with its "Add node" appears only once there are two.
#[component]
fn Nodes() -> impl IntoView {
    let state = AppState::get();
    let summary = move || {
        let nodes = state.nodes.get();
        match nodes.as_slice() {
            [node] => node.info.with(|info| {
                let other = match info.network {
                    Network::Mainnet => Network::Testnet,
                    Network::Testnet => Network::Mainnet,
                };
                format!(
                    "Zeal runs one node, {}. Add another to run {other} next to {}; the window then lists them in a sidebar.",
                    info.name, info.network
                )
            }),
            nodes => {
                let names: Vec<String> = nodes
                    .iter()
                    .map(|node| node.info.with(|info| info.name.clone()))
                    .collect();
                format!(
                    "Zeal runs {} nodes: {}. Each node's settings are on its pages.",
                    nodes.len(),
                    names.join(", ")
                )
            }
        }
    };
    view! {
        <fieldset>
            <legend>"Nodes"</legend>
            <p class="muted">{summary}</p>
            {backend::can_write().then(|| view! {
                <div class="buttons">
                    <button
                        type="button"
                        class="settings-add-node"
                        disabled=move || !state.nodes_loaded.get() || state.add_refused().is_some()
                        on:click=move |_| state.add_node.run(())
                    >
                        "Add a node…"
                    </button>
                    {move || state.add_refused().map(|why| view! { <span class="muted">{why}</span> })}
                </div>
            })}
        </fieldset>
    }
}

/// The free space at the folder in use: `212.4 GB free`, in the warning tone with an icon when
/// Mainnet would not fit, or `free space unknown`: the data folder row here and the add-node
/// dialog's.
pub(crate) fn free_space_view(free: Option<u64>) -> impl IntoView {
    let low = is_low_space(free);
    view! {
        <span class="data-dir-free" class:warn=low class:muted=!low>
            {low.then(warning_icon)}
            {free_space_text(free)}
            {low.then_some(" (Mainnet needs hundreds of GB; this drive may fill up)")}
        </span>
    }
}

/// What is installed and where it keeps its files, read-only.
#[component]
fn About() -> impl IntoView {
    let state = AppState::get();
    let note = Transient::<Result<String, String>>::new();
    let open = move |target: OpenTarget, what: &'static str| {
        note.clear();
        let node = state.node_untracked().id();
        spawn_local(async move {
            if let Err(failure) = api::open_path(target, Some(&node)).await {
                note.report(Err(format!("Could not open {what}: {failure}")));
            }
        });
    };
    let launcher = move || {
        state.update.with(|info| {
            info.as_ref()
                .map_or_else(|| "…".to_owned(), |info| info.current_version.clone())
        })
    };
    let zebrad = move || {
        state.node().stats.with(|stats| {
            stats
                .as_ref()
                .map_or_else(|| "not running".to_owned(), |s| s.zebrad_version.clone())
        })
    };
    let network = move || {
        if state.nodes_loaded.get() {
            state.node().info.with(|info| info.network.to_string())
        } else {
            "…".to_owned()
        }
    };
    view! {
        <fieldset class="about">
            <legend>"About"</legend>
            <Rows rows=vec![
                ("Zeal", launcher.into_any()),
                ("zebrad", zebrad.into_any()),
                ("Network", network.into_any()),
            ] />
            {(!backend::is_web()).then(|| view! {
                <div class="buttons">
                    <button type="button" on:click=move |_| open(OpenTarget::LogDir, "the logs folder")>
                        "Open logs folder"
                    </button>
                    <button type="button" on:click=move |_| open(OpenTarget::DataDir, "the data folder")>
                        "Open data folder"
                    </button>
                    <button type="button" on:click=move |_| open(OpenTarget::ConfigDir, "the config folder")>
                        "Open config folder"
                    </button>
                </div>
            })}
            <OutcomeNote outcome=note.signal() block=true />
        </fieldset>
    }
}

/// "Copy diagnostics": collects the text and copies it, or shows it when the clipboard is
/// denied.
#[component]
fn Diagnostics() -> impl IntoView {
    let busy = RwSignal::new(false);
    let note = Transient::<Result<String, String>>::new();
    let fallback = RwSignal::new(None::<String>);

    let copy = move |_| {
        busy.set(true);
        note.clear();
        fallback.set(None);
        spawn_local(async move {
            match api::copy_diagnostics().await {
                Ok(text) => match copy_to_clipboard(&text).await {
                    Ok(()) => note.report(Ok(
                        "Copied to the clipboard, ready to paste into an issue.".into(),
                    )),
                    Err(error) => {
                        note.report(Err(format!(
                            "Could not copy to the clipboard ({error}). Select the text below and copy it by hand."
                        )));
                        fallback.set(Some(text));
                    }
                },
                Err(error) => note.report(Err(format!("Could not collect diagnostics: {error}"))),
            }
            busy.set(false);
        });
    };

    view! {
        <fieldset>
            <legend>"Diagnostics"</legend>
            <p class="muted">
                "Versions, the node status, the settings, zebrad.toml and the last lines of the logs, for a bug report. The RPC cookie is never included."
            </p>
            <div class="buttons">
                <button type="button" disabled=move || busy.get() on:click=copy>
                    "Copy diagnostics"
                </button>
                <OutcomeNote outcome=note.signal() />
            </div>
            {move || {
                fallback
                    .get()
                    .map(|text| {
                        let lines = text.lines().count();
                        view! {
                            <details class="diagnostics" open>
                                <summary>{format!("Diagnostics ({lines} lines)")}</summary>
                                <pre>{text}</pre>
                            </details>
                        }
                    })
            }}
        </fieldset>
    }
}

/// What "Delete node data" says once the deletion freed `freed` bytes. The backend returns 0
/// when it did not measure the state, which is not shown as "0 bytes".
fn deleted_text(freed: u64) -> String {
    if freed > 0 {
        format!("Deleted the node data, freeing {}.", bytes(freed))
    } else {
        "Deleted the node data.".to_owned()
    }
}

/// "Delete node data": deletes the chain state after the user types [`DELETE_WORD`]. Only while
/// zebrad is stopped or failed.
#[component]
fn DeleteNodeData(busy: RwSignal<Option<Mutation>>) -> impl IntoView {
    let state = AppState::get();
    let allowed = data_change_open(state);
    let confirming = RwSignal::new(false);
    let deleting = move || busy.get() == Some(Mutation::DeleteNodeData);
    let outcome = Transient::<Result<String, String>>::new();

    let state_folder = move || {
        state
            .chosen_data_dir(state.node())
            .map(|dir| state_dir(&dir))
            .unwrap_or_else(|| "the state folder in the launcher's data folder".into())
    };
    let delete = move || {
        if busy.get_untracked().is_some() {
            return;
        }
        busy.set(Some(Mutation::DeleteNodeData));
        outcome.clear();
        // The node the user asked about, whichever is shown once the deletion ends.
        let node = state.node_untracked();
        let id = node.id();
        spawn_local(async move {
            outcome.report(match api::delete_node_data(&id).await {
                Ok(freed) => {
                    node.forget_chain();
                    Ok(deleted_text(freed))
                }
                Err(error) => Err(format!("Could not delete the node data: {error}")),
            });
            busy.set(None);
            confirming.set(false);
        });
    };

    view! {
        <fieldset>
            <legend>"Node data"</legend>
            <div class="buttons">
                <button
                    type="button"
                    disabled=move || busy.get().is_some() || confirming.get() || !allowed()
                    on:click=move |_| {
                        outcome.clear();
                        confirming.set(true);
                    }
                >
                    "Delete node data…"
                </button>
                <span class="muted">
                    {move || {
                        if allowed() {
                            "Frees the disk space the chain uses. The next start syncs from scratch."
                        } else {
                            "Stop the node to delete its data."
                        }
                    }}
                </span>
            </div>
            <Show when=move || confirming.get()>
                <TypedConfirm
                    word=DELETE_WORD
                    action="Delete"
                    busy_label="Deleting…"
                    busy=Signal::derive(deleting)
                    // Nothing typed enables Delete while the node runs or another change is in
                    // flight.
                    blocked=Signal::derive(move || {
                        !allowed()
                            || busy
                                .get()
                                .is_some_and(|mutation| mutation != Mutation::DeleteNodeData)
                    })
                    on_confirm=Callback::new(move |()| delete())
                    on_cancel=Callback::new(move |()| confirming.set(false))
                    class="delete-confirm"
                >
                    <p>
                        "This deletes the chain state in " <code>{state_folder}</code>
                        " and the node's stored history: zebrad.toml, the launcher settings, the logs and the RPC cookie stay. The next start syncs the chain from scratch, which takes a day or more on Mainnet."
                    </p>
                </TypedConfirm>
            </Show>
            <OutcomeNote outcome=outcome.signal() block=true />
        </fieldset>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The website's box, ticked by headless' default, said "off by default", the desktop's.
    #[test]
    fn the_unreachable_box_names_its_modes_default() {
        assert!(unreachable_label(Mode::Desktop).contains("off by default"));
        assert!(unreachable_label(Mode::Headless).contains("on by default"));
    }

    /// The setting's text names the networks crawled now, of those own nodes run on: Mainnet,
    /// once a node runs there (Testnet is never crawled), and Zeal's agent with its version.
    #[test]
    fn the_crawl_texts_braces_are_filled_for_each_set_of_networks() {
        let (main, test) = (Network::Mainnet, Network::Testnet);
        let later = "On Mainnet, once one of your nodes runs there: up to 4 short connections";
        let now = ". On Mainnet: up to 4 short connections";
        for (running, on) in [
            (&[][..], later),
            (&[test], later),
            (&[main], now),
            (&[test, main], now),
            (&[main, main], now),
        ] {
            let text = crawl_text(running);
            assert!(text.contains(on), "{running:?}: {text}");
            assert!(!text.contains(['{', '}']), "{text}");
            assert!(text.contains(&format!("labelled /Zeal:{}/,", env!("CARGO_PKG_VERSION"))));
            assert!(text.starts_with("Zeal connects to other Zcash nodes"));
            assert!(
                text.ends_with("an operator who blocks Zeal also blocks your nodes on this IP.")
            );
        }
    }

    #[test]
    fn a_free_space_reading_returning_after_the_row_went_away_is_dropped() {
        let owner = Owner::new();
        let (dir_in_use, free_in_use) = owner.with(|| {
            (
                Memo::new(|_| Some("/data".to_owned())),
                RwSignal::new(None::<Option<u64>>),
            )
        });
        // A reading for a folder no longer in use is dropped; one for the folder is shown.
        take_free_space(dir_in_use, free_in_use, "/old", Some(1));
        assert_eq!(free_in_use.get_untracked(), None);
        take_free_space(dir_in_use, free_in_use, "/data", Some(1));
        assert_eq!(free_in_use.get_untracked(), Some(Some(1)));
        // A second node unmounts the row, whose Show disposes what it owns, while a read on
        // a slow volume is still out.
        owner.cleanup();
        take_free_space(dir_in_use, free_in_use, "/data", Some(2));
        assert!(free_in_use.is_disposed());
    }

    /// Sweep 2's T10: Settings stays mounted, so the data folder's free space was read once,
    /// while Zeal opened. Days of sync later, or after Delete node data, the row still showed
    /// that figure, with or without the low-space warning it had then.
    #[test]
    fn the_free_space_is_read_each_time_settings_comes_on_screen_and_after_a_deletion() {
        use crate::app::tests::{run_tasks, test_tasks};

        test_tasks();
        let owner = Owner::new();
        owner.with(|| {
            let dir = RwSignal::new(Some("/data".to_owned()));
            let dir_in_use = Memo::new(move |_| dir.get());
            let (on_screen, deleting) = (RwSignal::new(true), RwSignal::new(false));
            let free_in_use = RwSignal::new(None::<Option<u64>>);
            let reads = StoredValue::new(Vec::<String>::new());
            let read = move |dir| reads.update_value(|reads| reads.push(dir));
            read_free_space(
                dir_in_use,
                on_screen.into(),
                deleting.into(),
                free_in_use,
                read,
            );
            run_tasks();
            assert_eq!(reads.get_value(), ["/data"], "the page shows");
            free_in_use.set(Some(Some(400_000_000_000)));
            // The Dashboard, or the window hidden to the tray, then Settings again.
            on_screen.set(false);
            run_tasks();
            on_screen.set(true);
            run_tasks();
            assert_eq!(reads.get_value().len(), 2, "the page shows again");
            // The figure read before stays until the new one lands.
            assert_eq!(free_in_use.get_untracked(), Some(Some(400_000_000_000)));
            // Delete node data: read once it ends, not as it starts.
            deleting.set(true);
            run_tasks();
            assert_eq!(reads.get_value().len(), 2, "the deletion starts");
            deleting.set(false);
            run_tasks();
            assert_eq!(reads.get_value().len(), 3, "the deletion ends");
            // Hidden, the folder changes: its old figure goes at once, and it is read as the
            // page shows again.
            on_screen.set(false);
            dir.set(Some("/big".to_owned()));
            run_tasks();
            assert_eq!(reads.get_value().len(), 3, "a hidden page reads nothing");
            assert_eq!(free_in_use.get_untracked(), None);
            on_screen.set(true);
            run_tasks();
            assert_eq!(reads.get_value()[3..], ["/big"]);
        });
    }

    #[test]
    fn a_deletion_of_unknown_size_does_not_say_it_freed_0_bytes() {
        // The backend returns 0 for a state it did not measure, as for a node's.
        assert_eq!(deleted_text(0), "Deleted the node data.");
        assert_eq!(
            deleted_text(312_400_000_000),
            "Deleted the node data, freeing 312.4 GB."
        );
    }

    #[test]
    fn stop_grace_must_be_in_range() {
        assert_eq!(parse_stop_grace(" 60 "), Ok(60));
        assert!(parse_stop_grace("4").is_err());
        assert!(parse_stop_grace("3601").is_err());
        assert!(parse_stop_grace("1.5").is_err());
        assert!(parse_stop_grace("").is_err());
    }

    fn node() -> NodeChoices {
        NodeChoices {
            autostart: true,
            network: Network::Mainnet,
            stop_grace_secs: 60,
        }
    }

    #[test]
    fn save_sends_only_the_node_fields_the_user_changed_to_the_node_they_were_for() {
        let id = |text: &str| NodeId::new(text).unwrap();
        let (a, b) = (id("zebrad-mainnet"), id("zebrad-testnet"));
        let on_a = node();
        let on_b = NodeChoices {
            autostart: false,
            network: Network::Testnet,
            stop_grace_secs: 120,
        };
        let base_a = (a.clone(), on_a.clone());
        // Several nodes: a theme edited on Settings, then B picked in the sidebar. The hidden
        // node fields still hold A's choices; Save must not move B to Mainnet.
        assert_eq!(
            node_update_to_send(false, Some(&base_a), &on_a, &b, &on_b),
            None
        );
        // Several nodes: A's autostart turned off on its Node settings page while a theme
        // edit waited here. Save must not turn it back on.
        let a_without_autostart = NodeChoices {
            autostart: false,
            ..on_a.clone()
        };
        assert_eq!(
            node_update_to_send(false, Some(&base_a), &on_a, &a, &a_without_autostart),
            None
        );
        // One node whose network changed elsewhere (the first-run wizard) while a launcher
        // field was edited here: the network field was not touched, so it is not sent back.
        let a_on_testnet = NodeChoices {
            network: Network::Testnet,
            ..on_a.clone()
        };
        assert_eq!(
            node_update_to_send(true, Some(&base_a), &on_a, &a, &a_on_testnet),
            None
        );
        // One node, the user unticked autostart here: that is sent, and only that.
        assert_eq!(
            node_update_to_send(true, Some(&base_a), &a_without_autostart, &a, &on_a),
            Some(NodeUpdate {
                autostart: Some(false),
                ..NodeUpdate::default()
            })
        );
        // An edit made for one node is not sent to another.
        assert_eq!(
            node_update_to_send(true, Some(&base_a), &a_without_autostart, &b, &on_b),
            None
        );
        assert_eq!(
            node_update_to_send(true, None, &a_without_autostart, &a, &on_a),
            None
        );
    }

    #[test]
    fn save_sends_only_the_launcher_fields_the_user_changed_over_what_is_stored() {
        let base = Settings::default();
        assert_eq!(base.grafana_url, None);
        // Dark chosen here and not saved, then Grafana connected on its own tab.
        let edited = Settings {
            theme: Theme::Dark,
            ..base.clone()
        };
        let connected = Settings {
            grafana_url: Some("http://127.0.0.1:3000/d/zebra".into()),
            ..base.clone()
        };
        // Save keeps the dashboard the user never touched here, and stores Dark.
        assert_eq!(
            settings_to_send(&base, &edited, &connected),
            Some(Settings {
                theme: Theme::Dark,
                ..connected.clone()
            })
        );
        // A URL typed here wins over the one stored elsewhere since, and so does clearing it.
        let typed = Settings {
            grafana_url: Some("http://localhost:3001".into()),
            ..edited.clone()
        };
        assert_eq!(
            settings_to_send(&base, &typed, &connected),
            Some(typed.clone())
        );
        let cleared = Settings {
            grafana_url: None,
            ..connected.clone()
        };
        assert_eq!(
            settings_to_send(&connected, &cleared, &connected),
            Some(cleared)
        );
        // The theme was set back to the one the form was filled with, and Dark was stored
        // since in another window: Save does not undo it.
        let dark_elsewhere = Settings {
            theme: Theme::Dark,
            ..base.clone()
        };
        assert_eq!(settings_to_send(&base, &base, &dark_elsewhere), None);
        // An edit that matches what is stored now sends nothing either.
        assert_eq!(settings_to_send(&base, &edited, &dark_elsewhere), None);
        // Network crawling turned on here is sent, over the dashboard connected elsewhere.
        let crawling = Settings {
            crawl_network: true,
            ..base.clone()
        };
        assert_eq!(
            settings_to_send(&base, &crawling, &connected),
            Some(Settings {
                crawl_network: true,
                ..connected.clone()
            })
        );
        // Measuring turned off here is sent, over a baseline the Performance page set since.
        let mut picked = connected.clone();
        picked.perf.baseline.mainnet = NodeId::new("zakura-mainnet");
        let mut off = base.clone();
        off.perf.enabled = false;
        let mut sent = picked.clone();
        sent.perf.enabled = false;
        assert_eq!(settings_to_send(&base, &off, &picked), Some(sent));
        assert_eq!(settings_to_send(&base, &base, &picked), None);
        // Each alert field on its own: the webhook URL and the status server typed here are
        // sent, and the heartbeat URL and the digest set in another window stay.
        let hook = Some("https://hooks.slack.com/services/T0/B0/x".to_owned());
        let addr = Some("127.0.0.1:9901".parse().expect("an address"));
        let mut typed = base.clone();
        (typed.alerts.webhook_url, typed.status_addr) = (hook.clone(), addr);
        let mut elsewhere = base.clone();
        elsewhere.alerts.heartbeat_url = Some("https://hc-ping.com/0f".into());
        elsewhere.alerts.digest = !base.alerts.digest;
        let mut sent = elsewhere.clone();
        (sent.alerts.webhook_url, sent.status_addr) = (hook, addr);
        assert_eq!(settings_to_send(&base, &typed, &elsewhere), Some(sent));
    }

    /// Sweep 5's W35: the website loads the settings once, so tab A's Save sent its old copy's
    /// untouched fields, and crawling that tab B had turned on since was turned off again.
    #[test]
    fn save_reads_the_stored_settings_again_so_an_older_tab_keeps_newer_changes() {
        use std::{
            cell::RefCell,
            pin::pin,
            task::{Context, Poll, Waker},
        };

        let tab_a = Settings::default();
        let tab_b = Settings {
            crawl_network: true,
            ..tab_a.clone()
        };
        let dark = Settings {
            theme: Theme::Dark,
            ..tab_a.clone()
        };
        // What Save sent before: tab A's copy as what is stored, which undoes tab B's change.
        let stale = settings_to_send(&tab_a, &dark, &tab_a).expect("the theme changed");
        assert!(!stale.crawl_network);

        let sent = RefCell::new(None);
        let get = || async { Ok(tab_b.clone()) };
        let set = |settings: Settings| {
            sent.replace(Some(settings.clone()));
            async { Ok(settings) }
        };
        let save = pin!(save_settings(Some(tab_a.clone()), dark, get, set));
        let Poll::Ready(stored) = save.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("the answers are ready at once");
        };
        let want = Settings {
            theme: Theme::Dark,
            ..tab_b.clone()
        };
        assert_eq!(stored, Ok(want.clone()));
        assert_eq!(sent.take(), Some(want));

        // Nothing changed here: nothing is sent, and the stored settings come back.
        let sent = RefCell::new(None);
        let set = |settings: Settings| {
            sent.replace(Some(settings.clone()));
            async { Ok(settings) }
        };
        let save = pin!(save_settings(Some(tab_a.clone()), tab_a, get, set));
        let Poll::Ready(stored) = save.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("the answers are ready at once");
        };
        assert_eq!(stored, Ok(tab_b.clone()));
        assert_eq!(sent.take(), None);
    }

    #[test]
    fn the_node_fields_follow_their_node_over_a_pending_launcher_edit() {
        let id = |text: &str| NodeId::new(text).unwrap();
        let (a, b) = (id("zebrad-mainnet"), id("zebrad-testnet"));
        let fields_for = |id: &NodeId, shown| NodeFieldsFor {
            id: id.clone(),
            shown,
        };
        // An untouched form is filled again whole; an edited one is kept while its node
        // fields stay with their node.
        assert_eq!(
            refill(true, Some(&fields_for(&a, true)), &fields_for(&a, true)),
            Refill::All
        );
        assert_eq!(
            refill(false, Some(&fields_for(&a, true)), &fields_for(&a, true)),
            Refill::Nothing
        );
        // Two nodes, A picked, Dark chosen and not saved, then B picked: the hidden node
        // fields take B's values.
        assert_eq!(
            refill(false, Some(&fields_for(&a, false)), &fields_for(&b, false)),
            Refill::Node
        );
        // A removed on B's Node settings page: B is the only node and its fields show here.
        assert_eq!(
            refill(false, Some(&fields_for(&b, false)), &fields_for(&b, true)),
            Refill::Node
        );
        // The first run changed the one node's id.
        assert_eq!(
            refill(false, Some(&fields_for(&a, true)), &fields_for(&b, true)),
            Refill::Node
        );
        // A second node added: the fields leave the page, with an edit they held.
        assert_eq!(
            refill(false, Some(&fields_for(&a, true)), &fields_for(&a, false)),
            Refill::Node
        );
        // The fields filled from B, a stop grace typed there is sent to B.
        let on_b = NodeChoices {
            autostart: false,
            network: Network::Testnet,
            stop_grace_secs: 30,
        };
        let edited = NodeChoices {
            stop_grace_secs: 120,
            ..on_b.clone()
        };
        assert_eq!(
            node_update_to_send(true, Some(&(b.clone(), on_b.clone())), &edited, &b, &on_b),
            Some(NodeUpdate {
                stop_grace_secs: Some(120),
                ..NodeUpdate::default()
            })
        );
    }

    #[test]
    fn a_draft_differs_by_a_choice_a_text_field_or_a_text_that_does_not_parse() {
        let stored = Settings::default();
        let stored_node = node();
        let fields = TextFields::from_stored(&stored, &stored_node);
        let differs = |draft: &Settings, node_draft: &NodeChoices, fields: &TextFields| {
            draft_differs(&stored, &stored_node, draft, node_draft, fields)
        };
        assert!(!differs(&stored, &stored_node, &fields));
        // A choice, the launcher's or the node's.
        let draft = Settings {
            close_to_tray: !stored.close_to_tray,
            ..stored.clone()
        };
        assert!(differs(&draft, &stored_node, &fields));
        let testnet = NodeChoices {
            network: Network::Testnet,
            ..node()
        };
        assert!(differs(&stored, &testnet, &fields));
        // A text field is read as it would be saved: padding is not a change, a new URL is.
        let padded = TextFields {
            stop_grace_secs: format!(" {} ", stored_node.stop_grace_secs),
            ..fields.clone()
        };
        assert!(!differs(&stored, &stored_node, &padded));
        let other_url = TextFields {
            grafana_url: "http://127.0.0.1:3000".into(),
            ..fields.clone()
        };
        assert!(differs(&stored, &stored_node, &other_url));
        let other_grace = TextFields {
            stop_grace_secs: "90".into(),
            ..fields.clone()
        };
        assert!(differs(&stored, &stored_node, &other_grace));
        // A text that does not parse differs whatever is stored, even where its parsed value
        // would read as the stored one: no URL is stored, and a bad URL is not "no URL".
        assert_eq!(stored.grafana_url, None);
        let bad_url = TextFields {
            grafana_url: "http://example.com".into(),
            ..fields.clone()
        };
        assert!(differs(&stored, &stored_node, &bad_url));
        let bad_grace = TextFields {
            stop_grace_secs: "0".into(),
            ..fields
        };
        assert!(differs(&stored, &stored_node, &bad_grace));
    }

    #[test]
    fn only_the_node_choices_that_changed_are_sent() {
        assert_eq!(node().update(&node()), None);
        let edited = NodeChoices {
            autostart: false,
            stop_grace_secs: 120,
            ..node()
        };
        assert_eq!(
            edited.update(&node()),
            Some(NodeUpdate {
                autostart: Some(false),
                stop_grace_secs: Some(120),
                ..NodeUpdate::default()
            })
        );
        let testnet = NodeChoices {
            network: Network::Testnet,
            ..node()
        };
        assert_eq!(
            testnet.update(&node()).and_then(|update| update.network),
            Some(Network::Testnet)
        );
    }

    /// Save's note: the launcher settings are saved before the node's choices, so a node
    /// change that fails after them is a partial save, not "nothing saved".
    #[test]
    fn save_note_reports_a_partial_save() {
        assert_eq!(save_note(Ok(()), None), Ok("Saved.".to_owned()));
        assert_eq!(save_note(Ok(()), Some(Ok(()))), Ok("Saved.".to_owned()));
        assert_eq!(
            save_note(Err("no backend".into()), None),
            Err("Could not save: no backend".to_owned())
        );
        assert_eq!(
            save_note(Ok(()), Some(Err("stop the node first".into()))),
            Err("Saved the launcher settings, but not the node's: stop the node first".to_owned())
        );
    }

    #[test]
    fn free_space_words() {
        assert_eq!(free_space_text(Some(212_400_000_000)), "212.4 GB free");
        assert_eq!(free_space_text(None), "free space unknown");
        assert_eq!(
            data_dir_saved_text(Some(400_000_000_000)),
            "Saved. 400.0 GB free there."
        );
        assert!(data_dir_saved_text(Some(1_000_000_000)).ends_with("this drive may fill up."));
        assert_eq!(
            data_dir_saved_text(None),
            "Saved. The free space there could not be read."
        );
    }

    /// The alerts' and the status server's fields: what is stored reads back unchanged, an
    /// emptied URL or a server turned off is none, and a URL Zeal does not send to or an
    /// address that does not parse is refused, as `set_settings` refuses them.
    #[test]
    fn the_alert_fields_round_trip_and_refuse_what_zeal_cannot_send_to() {
        let mut stored = Settings::default();
        stored.alerts.webhook_url = Some("https://hooks.slack.com/services/T0/B0/x".into());
        stored.alerts.heartbeat_url = Some("https://hc-ping.com/0f".into());
        stored.alerts.webhook_format = WebhookFormat::Json;
        stored.status_addr = Some("127.0.0.1:9901".parse().expect("an address"));
        let fields = TextFields::from_stored(&stored, &node());
        assert_eq!(edited(&stored, &fields), Ok(stored.clone()));
        let off = TextFields {
            status_on: false,
            webhook_url: " ".into(),
            heartbeat_url: String::new(),
            ..fields.clone()
        };
        let saved = edited(&stored, &off).expect("nothing to refuse");
        let alerts = (saved.alerts.webhook_url, saved.alerts.heartbeat_url);
        assert_eq!((saved.status_addr, alerts), (None, (None, None)));
        // Off by default, with headless's address ready for when it is turned on.
        let fresh = TextFields::from_stored(&Settings::default(), &node());
        assert_eq!(
            (fresh.status_on, &*fresh.status_addr),
            (false, "127.0.0.1:9900")
        );
        let long = format!("https://h/{}", "a".repeat(MAX_URL_LEN));
        for bad in ["ftp://example.com/hook", "hooks.example.com/x", &long] {
            assert!(parse_alert_url(bad).is_err(), "{bad}");
            let webhook = TextFields {
                webhook_url: bad.to_owned(),
                ..fields.clone()
            };
            let heartbeat = TextFields {
                heartbeat_url: bad.to_owned(),
                ..fields.clone()
            };
            assert!(edited(&stored, &webhook).is_err() && edited(&stored, &heartbeat).is_err());
        }
        let bad_addr = TextFields {
            status_addr: "localhost".into(),
            ..fields
        };
        assert!(edited(&stored, &bad_addr).is_err());
    }

    #[test]
    fn grafana_url_uses_the_shared_rule() {
        assert_eq!(parse_grafana_url(""), Ok(None));
        assert_eq!(parse_grafana_url("  "), Ok(None));
        assert_eq!(
            parse_grafana_url(" http://127.0.0.1:3000/d/zebra-overview "),
            Ok(Some("http://127.0.0.1:3000/d/zebra-overview".into()))
        );
        assert_eq!(
            parse_grafana_url("http://LOCALHOST:3000?orgId=1"),
            Ok(Some("http://LOCALHOST:3000?orgId=1".into()))
        );
        for bad in [
            "https://127.0.0.1:3000",
            "http://[::1]:3000",
            "http://grafana.example.com",
            "http://example.com@127.0.0.1:3000",
            "127.0.0.1:3000",
        ] {
            assert!(parse_grafana_url(bad).is_err(), "{bad} was accepted");
        }
    }
}
