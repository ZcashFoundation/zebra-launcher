//! The launcher settings form, plus the data directory, diagnostics and "Delete node data".
//! Save reads the settings again and sends `set_settings` them with the launcher fields the user
//! changed since the form was filled, so it does not undo a change made elsewhere meanwhile (the
//! Grafana tab's URL, another website tab). With one node the form also holds that node's start at launch, stop grace period
//! and network, as it did when they were the launcher's, and Save sends those the user changed
//! to `update_node`; its data folder changes through `choose_data_dir` right away. With several
//! nodes those fields are each node's and leave this page.

use std::net::SocketAddr;

use launcher_types::{
    Network, NodeId, OpenTarget, PerfSettings, Phase, STOP_GRACE_SECS, Settings, Theme,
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
        outcome_note::OutcomeNote, radio_choice::RadioChoice, rows::Rows, transient::Transient,
        update_mode_choice::UpdateModeChoice, updates::UpdateStatus,
    },
    node_state::NodeState,
    pages::{
        dashboard::ask_while,
        node_settings::fields::{
            DataDirRow, DeleteNodeData, Mutation, NodeChoices, NodeFieldsFor, Refill,
            data_change_open, node_update_to_send, parse_stop_grace, refill,
        },
        peers::cost_line,
    },
    theme::theme_text,
};

/// The appearance radios, in order.
const THEMES: [Theme; 3] = [Theme::System, Theme::Light, Theme::Dark];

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::node_settings::fields::tests::node;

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
