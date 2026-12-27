//! The website's sign-in page (docs/WEB.md): one field for a token from `zeal-headless token`,
//! sent once for a session cookie, and kept only in the field. It names the server only over an
//! app whose session ended, which was told its name: without a session the server tells
//! nothing. The page reloads after sign-out, and after a sign-in
//! unless the app under it carries on with the same session ([`web::resume`]), keeping any
//! unsaved draft. It wears this browser's theme, else the system's ([`theme::init_sign_in`]).

use leptos::{prelude::*, task::spawn_local};
use wasm_bindgen::JsValue;

use crate::{backend, theme, web};

/// Whether the page may send a token: only in a secure context (https, or this computer through
/// an SSH tunnel), so a token never crosses a network in clear.
pub fn may_send_token(is_secure_context: bool) -> bool {
    is_secure_context
}

/// The one line under the title: where a token comes from, and the command that prints one.
const TOKEN_HINT: (&str, &str) = ("Use the admin or viewer token from ", "zeal-headless token");

/// The page's title: the server's `name`, when a session told it.
fn title(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("Sign in to Zeal: {name}"),
        None => "Sign in to Zeal".to_owned(),
    }
}

/// What a sign-in's status, or its failure (`None`), means: `Ok` once the cookie is set. A 403
/// refused the `Origin`, which on a page that loaded is a proxy that rewrote `Host`.
fn signed_in(status: Option<u16>) -> Result<(), &'static str> {
    match status {
        Some(204) => Ok(()),
        Some(401) => Err("That token is not right."),
        Some(429) => Err("Too many sign-ins: wait a minute and try again."),
        Some(403) => Err("Refused: the proxy must pass the browser's Host on (docs/WEB.md)."),
        _ => Err("Zeal did not answer: try again."),
    }
}

/// The sign-in page, over the app once its session ended, with `note` saying why it shows.
#[component]
pub fn SignIn(note: Option<&'static str>) -> impl IntoView {
    // Without a session there is no app under the page to set the theme.
    theme::init_sign_in();
    let title = title(web::server_name().as_deref());
    let token = NodeRef::<leptos::html::Input>::new();
    token.on_load(|input| _ = input.focus());
    let error = RwSignal::new(note);
    let busy = RwSignal::new(false);
    let done = RwSignal::new(false);
    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        if !may_send_token(web_sys::window().is_some_and(|window| window.is_secure_context())) {
            return error.set(Some("Not a secure connection: use https or an SSH tunnel."));
        }
        let Some(field) = token.get_untracked() else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let body = format!("{{\"token\":{}}}", web::json(&JsValue::from(field.value())));
            let answer = web::fetch("POST", "/api/v1/login", Some(&body)).await;
            match signed_in(answer.ok().map(|(status, _)| status)) {
                Ok(()) if web::resume().await => done.set(true),
                Ok(()) => reload(),
                Err(message) => {
                    error.set(Some(message));
                    busy.set(false);
                }
            }
        });
    };
    // Gone once the app under it carries on: the token leaves the page with the field.
    view! {
        <Show when=move || !done.get()>
            <div class="modal-backdrop">
                <form class="modal sign-in" role="dialog" aria-modal="true" aria-labelledby="sign-in-title" on:submit=submit>
                    <h2 id="sign-in-title">{title.clone()}</h2>
                    <p class="muted">{TOKEN_HINT.0}<code>{TOKEN_HINT.1}</code></p>
                    <label>
                        <span>"Token"</span>
                        <input node_ref=token type="password" autocomplete="current-password" />
                    </label>
                    {move || error.get().map(|error| view! { <p class="error" role="alert">{error}</p> })}
                    <button type="submit" class="primary" disabled=busy>
                        "Sign in"
                    </button>
                </form>
            </div>
        </Show>
    }
}

/// The website's Sign out: it ends the session, and the reload shows the sign-in page. A
/// viewer's session shows a "read-only" badge before it.
#[component]
pub fn SignOut() -> impl IntoView {
    let sign_out = move |_| {
        spawn_local(async {
            let _ = web::fetch("POST", "/api/v1/logout", Some("{}")).await;
            reload();
        })
    };
    backend::is_web().then(|| {
        let badge =
            (!backend::can_write()).then(|| view! { <span class="chip">"read-only"</span> });
        view! { {badge}<button type="button" class="link" on:click=sign_out>"Sign out"</button> }
    })
}

fn reload() {
    let _ = web_sys::window().map(|window| window.location().reload());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_goes_only_over_a_secure_connection() {
        assert!(!may_send_token(false));
        assert!(may_send_token(true));
    }

    #[test]
    fn the_title_names_the_server_once_a_session_told_its_name() {
        assert_eq!(title(Some("bench-1")), "Sign in to Zeal: bench-1");
        assert_eq!(title(None), "Sign in to Zeal");
        assert_eq!(TOKEN_HINT.1, "zeal-headless token");
    }

    #[test]
    fn a_sign_in_answer_says_why_it_failed() {
        assert_eq!(signed_in(Some(204)), Ok(()));
        assert_eq!(signed_in(Some(401)), Err("That token is not right."));
        assert!(signed_in(Some(429)).is_err_and(|error| error.contains("Too many")));
        assert!(signed_in(Some(403)).is_err_and(|error| error.contains("Host")));
        assert_eq!(signed_in(Some(500)), signed_in(None));
    }
}
