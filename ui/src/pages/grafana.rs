//! The Grafana tab: the user's Grafana dashboards embedded in the app, behind a toolbar with a
//! dashboard picker, time range and refresh interval. While no Grafana URL is set, a setup card
//! explains the shipped observability stack and saves a URL into the settings. The URL lives
//! only here: the toolbar's "Change" opens the same card with it, to edit or disconnect.

use launcher_types::{OpenTarget, is_loopback_http_url};
use leptos::{prelude::*, task::spawn_local};

use crate::{
    api,
    app::AppState,
    clipboard::copy_to_clipboard,
    components::{outcome_note::OutcomeNote, transient::Transient},
    grafana_url::{
        DASHBOARDS, DEFAULT_UID, Range, Refresh, custom_uid, embed_url, host_in, uid_in,
    },
};

/// Where the shipped compose file publishes Grafana.
const SUGGESTED_URL: &str = "http://127.0.0.1:3000";

/// Starts the shipped Prometheus and Grafana stack (Docker Desktop; Linux adds an override).
/// The path is relative to a checkout of the repository below: the installed app does not carry
/// the compose files.
const COMPOSE_COMMAND: &str = "docker compose -f docs/observability/docker-compose.yml up -d";

/// The launcher's source repository, where the compose files and dashboards live.
const REPO_URL: &str = "https://github.com/ZcashFoundation/zebra-launcher";

/// The one rule for the URL, shared with the backend: it mirrors the CSP's `frame-src`.
const URL_ERROR: &str = "Only http:// URLs on 127.0.0.1 or localhost can be embedded.";

/// `localStorage` keys for the remembered picker choices.
const STORED_DASHBOARD: &str = "grafana.dashboard";
const STORED_RANGE: &str = "grafana.range";
const STORED_REFRESH: &str = "grafana.refresh";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// A remembered choice, `None` when storage is unavailable or has none.
fn remembered(key: &str) -> Option<String> {
    storage()?.get_item(key).ok().flatten()
}

/// Remembers a choice. Failures (storage disabled or full) are ignored: the choice still
/// applies for this session.
fn remember(key: &str, value: &str) {
    if let Some(storage) = storage() {
        let _ = storage.set_item(key, value);
    }
}

#[component]
pub fn Grafana() -> impl IntoView {
    let state = AppState::get();
    // `None` while the settings load, then the Grafana URL or `None` when there is none. Only a
    // change of the URL itself re-creates the page below.
    let url = Memo::new(move |_| {
        state.settings.with(|settings| {
            settings
                .as_ref()
                .map(|settings| settings.grafana_url.clone())
        })
    });
    // Whether the toolbar's "Change" opened the card over the dashboards.
    let changing = RwSignal::new(false);
    let done = Callback::new(move |()| changing.set(false));
    let change = Callback::new(move |()| changing.set(true));
    view! {
        {move || match (url.get(), changing.get()) {
            (None, _) => view! { <p class="muted grafana-loading">"Loading…"</p> }.into_any(),
            (Some(None), _) => view! { <Setup current=None on_done=done /> }.into_any(),
            (Some(Some(url)), true) => view! { <Setup current=Some(url) on_done=done /> }.into_any(),
            (Some(Some(url)), false) => view! { <Embedded url on_change=change /> }.into_any(),
        }}
    }
}

/// Stores `url` as the Grafana URL (`None` disconnects) over the settings read again first, so
/// a change made elsewhere meanwhile stays.
async fn store_url(url: Option<String>) -> api::ApiResult<launcher_types::Settings> {
    let mut settings = api::get_settings().await?;
    settings.grafana_url = url;
    api::set_settings(settings).await
}

/// The card shown while no Grafana URL is set (`current`): how to start the shipped stack, and
/// a URL field that saves into the settings. With a URL, only the field, filled with it, and
/// Cancel and Disconnect; `on_done` closes it.
#[component]
fn Setup(current: Option<String>, on_done: Callback<()>) -> impl IntoView {
    let state = AppState::get();
    let connected = current.is_some();
    let input = RwSignal::new(current.unwrap_or_else(|| SUGGESTED_URL.to_owned()));
    let saving = RwSignal::new(false);
    let save_error = RwSignal::new(None::<String>);
    let copy_note = Transient::<Result<String, String>>::new();

    let valid = Memo::new(move |_| input.with(|input| is_loopback_http_url(input.trim())));
    // The rule, shown as soon as something invalid is typed; an empty field just disables Save.
    let url_error = Memo::new(move |_| {
        let empty = input.with(|input| input.trim().is_empty());
        (!empty && !valid.get()).then_some(URL_ERROR)
    });

    let copy_command = move |_| {
        spawn_local(async move {
            copy_note.report(match copy_to_clipboard(COMPOSE_COMMAND).await {
                Ok(()) => Ok("Copied".to_owned()),
                Err(error) => Err(format!("Copy failed: {error}")),
            });
        });
    };

    let open_error = RwSignal::new(None::<String>);
    let open_repo = move |_| {
        open_error.set(None);
        spawn_local(async move {
            if let Err(error) = api::open_path(OpenTarget::Repo, None).await {
                open_error.try_set(Some(format!("Could not open the browser: {error}")));
            }
        });
    };

    let store = move |url: Option<String>| {
        saving.set(true);
        save_error.set(None);
        spawn_local(async move {
            match store_url(url).await {
                // A new URL swaps this card for the dashboards, which disposes its signals.
                Ok(stored) => {
                    state.settings.set(Some(stored));
                    on_done.run(());
                }
                Err(error) => {
                    save_error.try_set(Some(format!("Could not save: {error}")));
                }
            }
            saving.try_set(false);
        });
    };
    let use_this = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        let url = input.with_untracked(|input| input.trim().to_owned());
        if saving.get_untracked() || !is_loopback_http_url(&url) {
            return;
        }
        store(Some(url));
    };

    view! {
        <div class="grafana-setup-wrap">
            <div class="card grafana-setup">
                <h2>{if connected { "Change Grafana" } else { "Connect Grafana" }}</h2>
                <Show when=move || !connected>
                <p>
                    "zebrad exports Prometheus metrics while it runs. The launcher's source repository ships a Prometheus and Grafana stack with 14 Zebra dashboards in "
                    <code>"docs/observability/"</code>
                    ". Clone or download " <code>{REPO_URL}</code>
                    ", then start the stack with Docker from its root:"
                </p>
                <div class="buttons">
                    <button type="button" on:click=open_repo>"Open the repository"</button>
                    <OutcomeNote outcome=Signal::derive(move || open_error.get().map(Err)) />
                </div>
                <div class="grafana-command">
                    <pre>{COMPOSE_COMMAND}</pre>
                    <button type="button" on:click=copy_command>"Copy"</button>
                    <OutcomeNote outcome=copy_note.signal() />
                </div>
                <p class="muted grafana-linux">
                    "On Linux, add " <code>"-f docs/observability/docker-compose.linux.yml"</code>
                    " before " <code>"up"</code> "."
                </p>
                <p>
                    "Grafana must allow embedding. The shipped compose file sets "
                    <code>"GF_SECURITY_ALLOW_EMBEDDING=true"</code>
                    " and an anonymous viewer, so the dashboards load here without a login."
                </p>
                </Show>
                <form class="grafana-connect" novalidate on:submit=use_this>
                    <label class="grafana-field">
                        <span>"Grafana URL"</span>
                        <input
                            type="url"
                            spellcheck="false"
                            autocomplete="off"
                            class:invalid=move || url_error.get().is_some()
                            prop:value=move || input.get()
                            on:input=move |event| {
                                input.set(event_target_value(&event));
                                save_error.set(None);
                            }
                        />
                        {move || url_error.get().map(|error| view! { <span class="error">{error}</span> })}
                    </label>
                    <div class="buttons">
                        <button
                            type="submit"
                            class="primary"
                            disabled=move || saving.get() || !valid.get()
                        >
                            {move || if saving.get() { "Saving…" } else { "Use this Grafana" }}
                        </button>
                        {connected.then(|| view! {
                            <button type="button" disabled=move || saving.get() on:click=move |_| on_done.run(())>
                                "Cancel"
                            </button>
                            <button type="button" class="danger" disabled=move || saving.get() on:click=move |_| store(None)>
                                "Disconnect"
                            </button>
                        })}
                        <OutcomeNote outcome=Signal::derive(move || save_error.get().map(Err)) />
                    </div>
                </form>
            </div>
        </div>
    }
}

/// The toolbar and the embedded dashboard for one Grafana URL. Mounted anew when the URL
/// changes, so everything derived from it is plain data here.
#[component]
fn Embedded(url: String, on_change: Callback<()>) -> impl IntoView {
    let state = AppState::get();
    let host = host_in(&url);
    // The user's own dashboard first, when the URL names one this repository does not ship.
    let options: Vec<(String, String)> = custom_uid(&url)
        .into_iter()
        .map(|uid| (uid.clone(), format!("From your URL: {uid}")))
        .chain(
            DASHBOARDS
                .iter()
                .map(|dashboard| (dashboard.uid.to_owned(), dashboard.title.to_owned())),
        )
        .collect();

    // What the user picked here (remembered across launches); the URL's own dashboard and the
    // default stand in while there is no valid pick.
    let pick = RwSignal::new(remembered(STORED_DASHBOARD));
    let range = RwSignal::new(
        remembered(STORED_RANGE)
            .and_then(|key| Range::parse(&key))
            .unwrap_or_default(),
    );
    let refresh = RwSignal::new(
        remembered(STORED_REFRESH)
            .and_then(|key| Refresh::parse(&key))
            .unwrap_or_default(),
    );
    // Bumped by Reload: the frame is re-created with the same src.
    let reloads = RwSignal::new(0u64);
    let open_error = RwSignal::new(None::<String>);
    // The page, and its frame with it, exists only while the tab is shown (M3 §2.7): a hidden
    // frame would still run Grafana and its refresh loop, and reload on every theme change.

    let selected = {
        let url = url.clone();
        let options = options.clone();
        Memo::new(move |_| {
            pick.get()
                .filter(|pick| options.iter().any(|(uid, _)| uid == pick))
                .or_else(|| uid_in(&url))
                .unwrap_or_else(|| DEFAULT_UID.to_owned())
        })
    };
    // A memo, so only a change of these inputs reloads the frame.
    let src = {
        let url = url.clone();
        Memo::new(move |_| {
            embed_url(
                &url,
                &selected.get(),
                range.get(),
                refresh.get(),
                state.resolved_dark.get(),
            )
        })
    };

    let pick_dashboard = move |event| {
        let uid = event_target_value(&event);
        remember(STORED_DASHBOARD, &uid);
        pick.set(Some(uid));
    };
    let pick_range = move |event| {
        if let Some(picked) = Range::parse(&event_target_value(&event)) {
            remember(STORED_RANGE, picked.key());
            range.set(picked);
        }
    };
    let pick_refresh = move |event| {
        if let Some(picked) = Refresh::parse(&event_target_value(&event)) {
            remember(STORED_REFRESH, picked.key());
            refresh.set(picked);
        }
    };
    let open_in_browser = move |_| {
        open_error.set(None);
        spawn_local(async move {
            if let Err(error) = api::open_path(OpenTarget::Grafana, None).await {
                open_error.try_set(Some(format!("Could not open the browser: {error}")));
            }
        });
    };

    view! {
        <div class="toolbar grafana-toolbar">
            <select aria-label="Dashboard" prop:value=move || selected.get() on:change=pick_dashboard>
                {options
                    .iter()
                    .map(|(uid, title)| view! { <option value=uid.clone()>{title.clone()}</option> })
                    .collect_view()}
            </select>
            <select aria-label="Time range" prop:value=move || range.get().key() on:change=pick_range>
                {Range::ALL
                    .into_iter()
                    .map(|range| view! { <option value=range.key()>{range.label()}</option> })
                    .collect_view()}
            </select>
            <select aria-label="Refresh" prop:value=move || refresh.get().key() on:change=pick_refresh>
                {Refresh::ALL
                    .into_iter()
                    .map(|refresh| view! { <option value=refresh.key()>{refresh.label()}</option> })
                    .collect_view()}
            </select>
            <button type="button" on:click=move |_| reloads.update(|count| *count += 1)>
                "Reload"
            </button>
            <button type="button" on:click=open_in_browser>"Open in browser"</button>
            <OutcomeNote outcome=Signal::derive(move || open_error.get().map(Err)) />
            <span class="grafana-host">
                <span class="muted">{host}</span>
                <button type="button" class="link" on:click=move |_| on_change.run(())>
                    "Change"
                </button>
            </span>
        </div>
        <p class="muted grafana-hint">
            "Blank? Make sure Grafana is running at " <code>{url}</code>
            " and allows embedding (see " <code>"docs/GRAFANA.md"</code> " in the repository at "
            <code>{REPO_URL}</code> ")."
        </p>
        // Keyed on the reload counter, so Reload replaces the frame (a rebuilt frame with the
        // same src would be left alone); a pick or theme change updates the src in place.
        <For
            each=move || [reloads.get()]
            key=|generation| *generation
            children=move |_| {
                view! {
                    <iframe
                        class="grafana-frame"
                        title="Grafana dashboard"
                        src=move || src.get()
                        sandbox="allow-scripts allow-same-origin allow-forms"
                        referrerpolicy="no-referrer"
                    ></iframe>
                }
            }
        />
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The card's field takes what the backend and the CSP's `frame-src` take, trimmed.
    #[test]
    fn the_url_field_uses_the_shared_rule() {
        let valid = |input: &str| is_loopback_http_url(input.trim());
        for good in [
            " http://127.0.0.1:3000/d/zebra-overview ",
            "http://LOCALHOST:3000?orgId=1",
            SUGGESTED_URL,
        ] {
            assert!(valid(good), "{good} was refused");
        }
        for bad in [
            "",
            "https://127.0.0.1:3000",
            "http://[::1]:3000",
            "http://grafana.example.com",
            "http://example.com@127.0.0.1:3000",
            "127.0.0.1:3000",
        ] {
            assert!(!valid(bad), "{bad} was accepted");
        }
    }
}
