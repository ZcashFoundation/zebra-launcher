//! Zeal settings: the app-wide settings only (docs/WEB.md, README "Settings"). Each node's own
//! fields are on its Settings tab, and the Grafana URL on the Grafana page.
//!
//! Two save models, one per kind of field. A switch or a choice (Zeal updates, the tray, the
//! theme, network crawling, measuring block arrival) is stored as soon as it changes, with a
//! short "Saved." beside it. The alerts, which are typed, are saved together from a sticky
//! bar. Both read the stored settings again before they send them, so neither undoes a
//! change made elsewhere meanwhile (the Grafana page's URL, another website tab).
//!
//! On the website the theme is this browser's own (`localStorage`, see [`crate::theme`]), so
//! viewers choose it too; every other field reads as plain text for a viewer. A key that
//! headless.toml sets (crawling, measuring, the alerts, the status server) reads as it is, with
//! a "set in headless.toml" tag, and no save sends a change to it ([`keep_owned`]).

use std::net::SocketAddr;

use launcher_types::{
    Network, OpenTarget, PerfSettings, Phase, Settings, Theme,
    alerts::{AlertSettings, MAX_URL_LEN, WebhookFormat, is_webhook_url},
    map::CrawlLayer,
    peers::{PEERS_EVERY, PeerSetKind, PeersQuery},
    status::Mode,
    web::FileOwns,
};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api::{self, ApiResult},
    app::{AppState, Tab},
    backend,
    clipboard::copy_to_clipboard,
    components::{
        file_tag::file_tag, outcome_note::OutcomeNote, radio_choice::RadioChoice, rows::Rows,
        transient::Transient, update_mode_choice::UpdateModeChoice, updates::UpdateStatus,
    },
    node_state::NodeState,
    pages::{dashboard::ask_while, peers::cost_line},
    theme::{self, theme_text},
    update_text::update_mode_text,
};

/// The appearance radios, in order.
const THEMES: [Theme; 3] = [Theme::System, Theme::Light, Theme::Dark];

/// The status server's address the form offers when it is turned on: `zeal-headless`'s
/// (`launcher_core::http::DEFAULT_ADDR`).
const STATUS_ADDR: &str = "127.0.0.1:9900";

/// Network crawling in one line; [`crawl_text`] has the rest, behind "Details".
const CRAWL_HINT: &str = "Finds reachable nodes and who announces blocks first; about 15 MB a \
                          day; peers can see your public IP.";

/// Measuring block arrival in one line.
const PERF_HINT: &str = "Compares when your nodes hear of each new block, while 2 synced nodes \
                         share a network.";

/// The id of the line with the switch that measures block arrival, which the Compare page's
/// "Arrival measuring is off" links to.
pub(crate) const MEASURE_SWITCH_ID: &str = "settings-measure";

/// The alert fields that are typed as text, with the status server's switch, validated on Save.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TextFields {
    webhook_url: String,
    heartbeat_url: String,
    status_on: bool,
    status_addr: String,
}

impl TextFields {
    fn from_stored(settings: &Settings) -> Self {
        let addr = settings.status_addr.as_ref().map(SocketAddr::to_string);
        Self {
            webhook_url: settings.alerts.webhook_url.clone().unwrap_or_default(),
            heartbeat_url: settings.alerts.heartbeat_url.clone().unwrap_or_default(),
            status_on: addr.is_some(),
            status_addr: addr.unwrap_or_else(|| STATUS_ADDR.to_owned()),
        }
    }
}

/// `draft` with the alert text fields read into it, or the first one's error.
fn edited(draft: &Settings, fields: &TextFields) -> Result<Settings, String> {
    let mut settings = draft.clone();
    settings.alerts.webhook_url = parse_alert_url(&fields.webhook_url)?;
    settings.alerts.heartbeat_url = parse_alert_url(&fields.heartbeat_url)?;
    settings.status_addr = parse_status_addr(fields.status_on, &fields.status_addr)?;
    Ok(settings)
}

/// The part of the settings the Alerts form edits: what its bar compares.
fn alert_part(settings: &Settings) -> (&AlertSettings, Option<SocketAddr>) {
    (&settings.alerts, settings.status_addr)
}

/// The UNREACHABLE box's hint in `mode`, with that mode's default ([`AlertSettings::for_mode`]).
fn unreachable_hint(mode: Mode) -> &'static str {
    if AlertSettings::for_mode(mode).unreachable {
        "On by default on a server, which should take inbound peers."
    } else {
        "Off by default, as a computer behind NAT gets no inbound peers."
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

/// What Save sends to `set_settings` when the form's fields read `edited` and were filled from
/// `base`: the settings stored now (`stored`) with the fields the user changed since the form
/// was filled; nothing when that changes nothing. A change made elsewhere (the Grafana page's
/// URL, a switch on this page, another window) does not refill the form over a pending edit,
/// so a field the user did not touch may hold an older value, and sending it would undo that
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
        // The baseline is the Compare page's.
        perf: PerfSettings {
            enabled: pick(&perf.enabled, &base.perf.enabled, &stored.perf.enabled),
            ..stored.perf.clone()
        },
        ..stored.clone()
    };
    (send != *stored).then_some(send)
}

/// `send` with each key headless.toml `owns` as `stored` has it: the website's server refuses a
/// change to one (422), so no save sends it, even from a form filled before a reload made the
/// key the file's.
fn keep_owned(owns: &FileOwns, stored: &Settings, mut send: Settings) -> Settings {
    if owns.alerts {
        send.alerts = stored.alerts.clone();
    }
    if owns.status_addr {
        send.status_addr = stored.status_addr;
    }
    if owns.perf {
        send.perf = stored.perf.clone();
    }
    if owns.crawl {
        send.crawl_network = stored.crawl_network;
    }
    send
}

/// Saves the form's fields `edited`, filled from `base`, over the settings stored now, read
/// again first (`get`), and returns them as stored (`set`'s answer). The copy the page holds is
/// older: a website tab is not told of another tab's Save, a Compare baseline or a reload's
/// headless.toml, and sending that copy's untouched fields would undo them, or be refused as
/// headless.toml's keys, which it `owns` ([`keep_owned`]). Without a `base`, `edited` is sent
/// whole.
async fn save_settings<G, S>(
    owns: &FileOwns,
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
    let send =
        settings_to_send(&base, &edited, &stored).map(|send| keep_owned(owns, &stored, send));
    match send.filter(|send| *send != stored) {
        Some(send) => set(send).await,
        None => Ok(stored),
    }
}

/// True when the Alerts form differs from what is stored: a choice in `draft`, or a text field
/// that reads differently. Only the alert fields count: the switches above are stored as they
/// change. A text that does not parse differs whatever is stored, even where its parsed value
/// would read as the stored one (a bad URL where none is stored): the user typed something the
/// form will not save, so Discard is offered and a change made elsewhere does not refill the
/// form over it.
fn draft_differs(stored: &Settings, draft: &Settings, fields: &TextFields) -> bool {
    !edited(draft, fields).is_ok_and(|edited| alert_part(&edited) == alert_part(stored))
}

/// The Network crawling details (docs/MAP.md#network-crawling), for the networks it would crawl
/// now of those the own nodes run on (`running`): Mainnet, once a node runs there.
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

/// "on" or "off", for a switch a website viewer reads as text.
fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// Stores a switch or a choice as soon as it changes, over the settings read again first, and
/// says "Saved." beside it. While one change is stored, the controls that share it wait.
#[derive(Clone, Copy)]
struct Applier {
    state: AppState,
    busy: RwSignal<bool>,
    note: Transient<Result<String, String>>,
}

impl Applier {
    fn new() -> Self {
        Self {
            state: AppState::get(),
            busy: RwSignal::new(false),
            note: Transient::new(),
        }
    }

    fn apply(self, change: impl FnOnce(&mut Settings) + 'static) {
        if self.busy.get_untracked() || !backend::can_write() {
            return;
        }
        self.busy.set(true);
        self.note.clear();
        spawn_local(async move {
            let saved = async {
                let stored = api::get_settings().await?;
                let mut next = stored.clone();
                change(&mut next);
                let next = self
                    .state
                    .owns
                    .with_untracked(|owns| keep_owned(owns, &stored, next));
                match next == stored {
                    true => Ok(stored),
                    false => api::set_settings(next).await,
                }
            };
            match saved.await {
                Ok(stored) => {
                    self.state.settings.set(Some(stored));
                    self.note.report(Ok("Saved.".to_owned()));
                }
                Err(error) => {
                    // The control shows what is stored again.
                    self.state.settings.update(|_| ());
                    self.note.report(Err(format!("Could not save: {error}")));
                }
            }
            _ = self.busy.try_set(false);
        });
    }

    /// A check box stored as it changes, with a one-line `hint`; a viewer reads `label: on`.
    /// Where headless.toml sets it (`owned`), it cannot change and says so.
    fn check(
        self,
        label: &'static str,
        hint: Option<&'static str>,
        owned: fn(&FileOwns) -> bool,
        get: fn(&Settings) -> bool,
        set: fn(&mut Settings, bool),
    ) -> AnyView {
        let (settings, owns) = (self.state.settings, self.state.owns);
        let value = move || settings.with(|s| s.as_ref().is_some_and(get));
        let file = move || owns.with(owned);
        let tag = move || file().then(file_tag);
        if !backend::can_write() {
            return view! { <p class="readonly">{move || format!("{label}: {}", on_off(value()))}{tag}</p> }
                .into_any();
        }
        view! {
            <label class="check">
                <input
                    type="checkbox"
                    disabled=move || self.busy.get() || file()
                    prop:checked=value
                    on:change=move |event| {
                        let on = event_target_checked(&event);
                        self.apply(move |s| set(s, on));
                    }
                />
                {label}
                {tag}
            </label>
            {hint.map(|hint| view! { <p class="muted hint">{hint}</p> })}
        }
        .into_any()
    }
}

#[component]
pub fn SettingsPage() -> impl IntoView {
    let state = AppState::get();
    let web = backend::is_web();
    view! {
        <Show
            when=move || state.settings.with(Option::is_some)
            fallback=|| view! { <p class="muted">"Loading settings…"</p> }
        >
            <div class="settings">
                {(!web).then(|| view! { <ZealUpdates /> })}
                <General />
                <NetworkData />
                <Alerts />
                <Help />
            </div>
        </Show>
    }
}

/// The update mode, stored as it changes, and the updater's state in one line.
#[component]
fn ZealUpdates() -> impl IntoView {
    let applier = Applier::new();
    let settings = applier.state.settings;
    if !backend::can_write() {
        let mode = move || settings.with(|s| s.as_ref().map(|s| update_mode_text(s.update_mode).0));
        return view! {
            <fieldset>
                <legend>"Zeal updates"</legend>
                <p class="readonly">{move || format!("Updates: {}", mode().unwrap_or("…"))}</p>
            </fieldset>
        }
        .into_any();
    }
    view! {
        <fieldset>
            <legend>"Zeal updates"</legend>
            <UpdateModeChoice
                name="update-mode"
                selected=Signal::derive(move || settings.with(|s| s.as_ref().map(|s| s.update_mode)))
                on_select=Callback::new(move |mode| applier.apply(move |s| s.update_mode = mode))
            />
            <OutcomeNote outcome=applier.note.signal() block=true />
            <UpdateStatus />
        </fieldset>
    }
    .into_any()
}

/// The tray (desktop) and the theme. On the website the theme is this browser's.
#[component]
fn General() -> impl IntoView {
    let applier = Applier::new();
    let state = applier.state;
    let web = backend::is_web();
    let selected = Signal::derive(move || {
        Some(match web {
            true => state.browser_theme.get().unwrap_or_default(),
            false => state
                .settings
                .with(|s| s.as_ref().map(|s| s.theme).unwrap_or_default()),
        })
    });
    let choose = Callback::new(move |chosen: Theme| match web {
        true => {
            theme::keep_in_browser(chosen);
            state.browser_theme.set(Some(chosen));
            applier.note.report(Ok("Saved in this browser.".to_owned()));
        }
        false => applier.apply(move |s| s.theme = chosen),
    });
    view! {
        <fieldset>
            <legend>"General"</legend>
            {(!web).then(|| applier.check(
                "Keep running in the tray when the window is closed",
                None,
                |_| false,
                |s| s.close_to_tray,
                |s, on| s.close_to_tray = on,
            ))}
            <div class="theme-choice" role="radiogroup" aria-label="Theme">
                <span class="theme-label">"Theme"</span>
                <RadioChoice
                    name="theme"
                    options=THEMES
                        .into_iter()
                        .map(|theme| (theme, theme_text(theme), ""))
                        .collect()
                    selected
                    on_select=choose
                    value=Theme::as_str
                />
            </div>
            <OutcomeNote outcome=applier.note.signal() block=true />
        </fieldset>
    }
}

/// Network crawling and measuring block arrival, each stored as it changes.
#[component]
fn NetworkData() -> impl IntoView {
    let applier = Applier::new();
    let state = applier.state;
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
    view! {
        <fieldset>
            <legend>"Network data"</legend>
            {applier.check(
                "Network crawling",
                Some(CRAWL_HINT),
                |owns| owns.crawl,
                |s| s.crawl_network,
                |s, on| s.crawl_network = on,
            )}
            <details class="settings-details">
                <summary>"Details"</summary>
                <p class="muted">{move || crawl_text(&running())}</p>
                <p class="muted">{cost}</p>
            </details>
            <div id=MEASURE_SWITCH_ID>
                {applier.check(
                    "Measure block arrival",
                    Some(PERF_HINT),
                    |owns| owns.perf,
                    |s| s.perf.enabled,
                    |s, on| s.perf.enabled = on,
                )}
            </div>
            <OutcomeNote outcome=applier.note.signal() block=true />
        </fieldset>
    }
}

/// The alerts and the status server, typed and saved together from a sticky bar. A website
/// viewer reads them as text.
#[component]
fn Alerts() -> impl IntoView {
    let state = AppState::get();
    let web = backend::is_web();
    let write = backend::can_write();
    let draft = RwSignal::new(None::<Settings>);
    // The settings `draft` was filled from: Save sends only the fields edited since.
    let settings_base = RwSignal::new(None::<Settings>);
    let fields = RwSignal::new(TextFields::default());
    let busy = RwSignal::new(false);
    // The outcome of Save, or why it is refused; the next edit clears it.
    let outcome = Transient::<Result<String, String>>::new();
    let reset = move || {
        let loaded = state.settings.get_untracked();
        fields.set(
            loaded
                .as_ref()
                .map(TextFields::from_stored)
                .unwrap_or_default(),
        );
        settings_base.set(loaded.clone());
        draft.set(loaded);
    };
    // Fill the form when the settings arrive, and again when they change elsewhere (a switch
    // above, another window) while the form is not edited.
    Effect::new(move |previous: Option<Option<Settings>>| {
        let loaded = state.settings.get();
        let untouched = match &previous {
            Some(Some(previous)) => draft.with_untracked(|draft| match draft {
                Some(draft) => {
                    !fields.with_untracked(|fields| draft_differs(previous, draft, fields))
                }
                None => true,
            }),
            _ => true,
        };
        if loaded.is_some() && untouched {
            reset();
        }
        loaded
    });
    let refused = Memo::new(move |_| {
        let refused = |draft: &Settings| fields.with(|f| edited(draft, f).is_err());
        draft.with(|draft| draft.as_ref().is_some_and(refused))
    });
    // Save and Discard are offered while the form differs from what is stored.
    let dirty = move || {
        draft.with(|draft| {
            let Some(draft) = draft else {
                return false;
            };
            state.settings.with(|stored| match stored {
                Some(stored) => fields.with(|fields| draft_differs(stored, draft, fields)),
                None => true,
            })
        })
    };
    let save = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        if busy.get_untracked() || !write {
            return;
        }
        let Some(draft) = draft.get_untracked() else {
            return;
        };
        let Ok(settings) = fields.with_untracked(|f| edited(&draft, f)) else {
            outcome.report(Err("Fix the highlighted fields first.".into()));
            return;
        };
        let base = settings_base.get_untracked();
        busy.set(true);
        outcome.clear();
        spawn_local(async move {
            let owns = state.owns.get_untracked();
            match save_settings(&owns, base, settings, api::get_settings, api::set_settings).await {
                Ok(stored) => {
                    state.settings.set(Some(stored));
                    reset();
                    outcome.report(Ok("Saved.".to_owned()));
                }
                Err(error) => outcome.report(Err(format!("Could not save: {error}"))),
            }
            busy.set(false);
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
    // The website never serves the alert URLs (docs/WEB.md): the first digits of the webhook's
    // sha256, which the status document carries, stand in. It is read each time the page comes
    // on screen, as a reload may change it; `None` until read.
    let shown = move || state.tab.get() == Tab::Settings && state.shown.get();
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
        Some(Some(hash)) => format!("Webhook: configured (its sha256 begins {hash})"),
        Some(None) => "Webhook: none".to_owned(),
        None => "Webhook: kept on the server".to_owned(),
    };
    let mode = if web { Mode::Headless } else { Mode::Desktop };
    // What headless.toml sets reads as it is, tagged: the alerts' choices, the status server.
    let alerts_file = move || state.owns.with(|owns| owns.alerts);
    let status_file = move || state.owns.with(|owns| owns.status_addr);
    let alerts_tag = move || alerts_file().then(file_tag);
    let status_tag = move || status_file().then(file_tag);
    let status_line = move || {
        state.settings.with(|s| {
            let addr = s.as_ref().and_then(|s| s.status_addr);
            format!(
                "Status server: {}",
                addr.map_or_else(|| "off".to_owned(), |addr| addr.to_string())
            )
        })
    };

    if !write {
        // A viewer: plain values, no controls.
        let stored = move |read: fn(&Settings) -> String| {
            move || {
                state
                    .settings
                    .with(|s| s.as_ref().map(read).unwrap_or_default())
            }
        };
        return view! {
            <fieldset>
                <legend>"Alerts"{alerts_tag}</legend>
                {match web {
                    true => view! { <p class="readonly">{hook_line}</p> }.into_any(),
                    false => view! {
                        <p class="readonly">
                            {stored(|s| format!(
                                "Webhook: {}",
                                if s.alerts.webhook_url.is_some() { "configured" } else { "none" },
                            ))}
                        </p>
                    }
                    .into_any(),
                }}
                <p class="readonly">
                    {stored(|s| format!(
                        "Webhook format: {}",
                        if s.alerts.webhook_format == WebhookFormat::Json { "JSON" } else { "text" },
                    ))}
                </p>
                <p class="readonly">{stored(|s| format!("Daily digest: {}", on_off(s.alerts.digest)))}</p>
                <p class="readonly">
                    {stored(|s| format!("UNREACHABLE alerts: {}", on_off(s.alerts.unreachable)))}
                </p>
                <p class="readonly">{status_line}{status_tag}</p>
            </fieldset>
        }
        .into_any();
    }

    view! {
        <form class="alerts-form" on:submit=save>
            <fieldset disabled=move || busy.get()>
                <legend>"Alerts"{alerts_tag}</legend>
                {web.then(|| view! { <p class="readonly">{hook_line}</p> })}
                {move || (!web && !alerts_file()).then(|| text_field(
                    ["Webhook URL", "https://hooks.slack.com/services/…", "Alerts are POSTed here (docs/ALERTS.md)."],
                    (fields, outcome),
                    |f| &f.webhook_url,
                    |f, url| f.webhook_url = url,
                    |f| parse_alert_url(&f.webhook_url).err(),
                ))}
                <label class="check">
                    <input type="checkbox" disabled=alerts_file prop:checked=read(|s| s.alerts.webhook_format == WebhookFormat::Json)
                        on:change=move |event| update(|s, json| s.alerts.webhook_format = if json { WebhookFormat::Json } else { WebhookFormat::Text }, event_target_checked(&event)) />
                    "Send JSON instead of text (Slack, Google Chat)"
                </label>
                {move || (!web && !alerts_file()).then(|| text_field(
                    ["Heartbeat URL", "https://…", "Asked every 5 minutes while the alerts work: a dead man's switch."],
                    (fields, outcome),
                    |f| &f.heartbeat_url,
                    |f, url| f.heartbeat_url = url,
                    |f| parse_alert_url(&f.heartbeat_url).err(),
                ))}
                <label class="check">
                    <input type="checkbox" disabled=alerts_file prop:checked=read(|s| s.alerts.digest)
                        on:change=move |event| update(|s, v| s.alerts.digest = v, event_target_checked(&event)) />
                    "Send a daily digest of every node"
                </label>
                <label class="check">
                    <input type="checkbox" disabled=alerts_file prop:checked=read(|s| s.alerts.unreachable)
                        on:change=move |event| update(|s, v| s.alerts.unreachable = v, event_target_checked(&event)) />
                    "Send UNREACHABLE too"
                </label>
                <p class="muted hint">{unreachable_hint(mode)}</p>
                <Show
                    when=move || !status_file()
                    fallback=move || view! { <p class="readonly">{status_line}{status_tag}</p> }
                >
                <label class="check">
                    <input type="checkbox" prop:checked=move || fields.with(|f| f.status_on)
                        on:change=move |event| {
                            fields.update(|f| f.status_on = event_target_checked(&event));
                            outcome.clear();
                        } />
                    "Serve the status document over HTTP"
                </label>
                </Show>
                <Show when=move || fields.with(|f| f.status_on) && !status_file()>
                    {text_field(
                        ["Status server address", STATUS_ADDR, "Read as Zeal starts. It has no authentication: keep it on 127.0.0.1."],
                        (fields, outcome),
                        |f| &f.status_addr,
                        |f, addr| f.status_addr = addr,
                        |f| parse_status_addr(true, &f.status_addr).err(),
                    )}
                </Show>
            </fieldset>
            // Sticky at the page's bottom while the form is on screen, as on a node's Settings;
            // gone while headless.toml sets all it holds.
            <div
                class="cfg-footer"
                style:display=move || (alerts_file() && status_file()).then_some("none")
            >
                <div class="cfg-bar">
                    <div class="cfg-changes">
                        <span>{move || if dirty() { "Unsaved alert changes" } else { "No changes" }}</span>
                    </div>
                    <OutcomeNote outcome=outcome.signal() />
                    <div class="buttons">
                        <button
                            type="button"
                            disabled=move || busy.get() || !dirty()
                            on:click=move |_| {
                                reset();
                                outcome.clear();
                            }
                        >
                            "Discard"
                        </button>
                        <button
                            type="submit"
                            class="primary"
                            disabled=move || busy.get() || !dirty() || refused.get()
                        >
                            {move || if busy.get() { "Saving…" } else { "Save" }}
                        </button>
                    </div>
                </div>
            </div>
        </form>
    }
    .into_any()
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

/// Zeal's version and, on the desktop, "Copy diagnostics" for a bug report (shown on the page
/// when the clipboard is denied) and the logs folder.
#[component]
fn Help() -> impl IntoView {
    let state = AppState::get();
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
    let open_logs = move |_| {
        note.clear();
        spawn_local(async move {
            if let Err(failure) = api::open_path(OpenTarget::LogDir, None).await {
                note.report(Err(format!("Could not open the logs folder: {failure}")));
            }
        });
    };
    let version = move || {
        state.update.with(|info| {
            info.as_ref()
                .map_or_else(|| "…".to_owned(), |info| info.current_version.clone())
        })
    };
    view! {
        <fieldset class="about">
            <legend>"Help"</legend>
            <Rows rows=vec![("Zeal version", version.into_any())] />
            {(!backend::is_web()).then(|| view! {
                <p class="muted">{DIAGNOSTICS_HINT}</p>
                <div class="buttons">
                    <button type="button" disabled=move || busy.get() on:click=copy>
                        "Copy diagnostics"
                    </button>
                    <button type="button" on:click=open_logs>"Open logs folder"</button>
                    <OutcomeNote outcome=note.signal() />
                </div>
                {move || {
                    fallback.get().map(|text| {
                        let lines = text.lines().count();
                        view! {
                            <details class="diagnostics" open>
                                <summary>{format!("Diagnostics ({lines} lines)")}</summary>
                                <pre>{text}</pre>
                            </details>
                        }
                    })
                }}
            })}
        </fieldset>
    }
}

/// What "Copy diagnostics" collects, in one line. Every node kind has its own config file, so
/// none is named.
const DIAGNOSTICS_HINT: &str = "Versions, Zeal's settings and log, and each node's status, \
                                config and last log lines, for a bug report. RPC cookies are \
                                never included.";

#[cfg(test)]
mod tests {
    use super::*;

    /// The website's box, ticked by headless' default, said "off by default", the desktop's.
    /// The reason is a hint under the box, not part of its label.
    #[test]
    fn the_unreachable_hint_names_its_modes_default() {
        assert!(unreachable_hint(Mode::Desktop).starts_with("Off by default"));
        assert!(unreachable_hint(Mode::Headless).starts_with("On by default"));
    }

    /// Diagnostics cover every node kind, so the hint names no one kind's config file, and the
    /// one-line hints stay one line.
    #[test]
    fn the_hints_are_short_and_name_no_one_node_kind() {
        assert!(!DIAGNOSTICS_HINT.contains("zebrad"), "{DIAGNOSTICS_HINT}");
        for hint in [CRAWL_HINT, PERF_HINT, DIAGNOSTICS_HINT] {
            assert!(hint.len() < 160, "{hint}");
            assert!(!hint.contains("  "), "{hint}");
        }
        assert_eq!((on_off(true), on_off(false)), ("on", "off"));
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
        // Measuring turned off here is sent, over a baseline the Compare page set since.
        let mut picked = connected.clone();
        picked.perf.baseline.mainnet = launcher_types::NodeId::new("zakura-mainnet");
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

        let none = FileOwns::default();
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
        let save = pin!(save_settings(&none, Some(tab_a.clone()), dark, get, set));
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
        let save = pin!(save_settings(&none, Some(tab_a.clone()), tab_a, get, set));
        let Poll::Ready(stored) = save.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("the answers are ready at once");
        };
        assert_eq!(stored, Ok(tab_b.clone()));
        assert_eq!(sent.take(), None);
    }

    /// The website's server refuses a change to a key headless.toml sets (422): no save sends
    /// one, from a form filled before the file set it either, so that 422 cannot be reached from
    /// the page. The keys the file leaves out are still sent.
    #[test]
    fn no_save_changes_a_key_headless_toml_owns() {
        use std::{
            cell::RefCell,
            pin::pin,
            task::{Context, Poll, Waker},
        };

        let owns = FileOwns {
            status_addr: true,
            alerts: true,
            perf: true,
            crawl: true,
            ..FileOwns::default()
        };
        let stored = Settings::default();
        let mut edited = stored.clone();
        edited.alerts.digest = !stored.alerts.digest;
        edited.alerts.unreachable = !stored.alerts.unreachable;
        edited.status_addr = None;
        edited.perf.enabled = !stored.perf.enabled;
        edited.crawl_network = !stored.crawl_network;
        let kept = keep_owned(&owns, &stored, edited.clone());
        assert_eq!(kept, stored, "every edit was to a key the file owns");
        assert_eq!(
            keep_owned(&FileOwns::default(), &stored, edited.clone()),
            edited
        );
        // The theme is the website's: it goes, with the file's keys as stored.
        let mut themed = edited.clone();
        themed.theme = Theme::Dark;
        let want = Settings {
            theme: Theme::Dark,
            ..stored.clone()
        };
        assert_eq!(keep_owned(&owns, &stored, themed.clone()), want);

        let poll = |edited: Settings| {
            let sent = RefCell::new(None);
            let get = || async { Ok(stored.clone()) };
            let set = |settings: Settings| {
                sent.replace(Some(settings.clone()));
                async { Ok(settings) }
            };
            let save = pin!(save_settings(&owns, Some(stored.clone()), edited, get, set));
            let Poll::Ready(_) = save.poll(&mut Context::from_waker(Waker::noop())) else {
                panic!("the answers are ready at once");
            };
            sent.take()
        };
        assert_eq!(poll(edited), None, "nothing to send");
        assert_eq!(poll(themed), Some(want));
    }

    #[test]
    fn a_draft_differs_by_an_alert_choice_a_text_field_or_a_text_that_does_not_parse() {
        let stored = Settings::default();
        let fields = TextFields::from_stored(&stored);
        let differs = |draft: &Settings, fields: &TextFields| draft_differs(&stored, draft, fields);
        assert!(!differs(&stored, &fields));
        // An alert choice.
        let mut draft = stored.clone();
        draft.alerts.digest = !stored.alerts.digest;
        assert!(differs(&draft, &fields));
        // A switch above the form is stored as it changes: it is not the form's change.
        let tray = Settings {
            close_to_tray: !stored.close_to_tray,
            crawl_network: !stored.crawl_network,
            ..stored.clone()
        };
        assert!(!differs(&tray, &fields));
        // A text field is read as it would be saved: padding is not a change, a new URL is.
        let padded = TextFields {
            webhook_url: "  ".into(),
            ..fields.clone()
        };
        assert!(!differs(&stored, &padded));
        let other_url = TextFields {
            webhook_url: "https://hooks.example.com/x".into(),
            ..fields.clone()
        };
        assert!(differs(&stored, &other_url));
        // A text that does not parse differs whatever is stored, even where its parsed value
        // would read as the stored one: no URL is stored, and a bad URL is not "no URL".
        assert_eq!(stored.alerts.webhook_url, None);
        let bad_url = TextFields {
            webhook_url: "hooks.example.com".into(),
            ..fields
        };
        assert!(differs(&stored, &bad_url));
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
        let fields = TextFields::from_stored(&stored);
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
        let fresh = TextFields::from_stored(&Settings::default());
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
}
