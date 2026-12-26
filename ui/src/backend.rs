//! Which backend the UI talks to: Tauri's in the Tauri webview, the website's server
//! ([`web`](crate::web)) on a page zeal-headless served, and the [mock](crate::mock) otherwise.

use wasm_bindgen::JsValue;

use crate::{tauri, web};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Tauri,
    Web,
    Mock,
}

impl Backend {
    /// The backend of a page with Tauri's global or not, and with the `<meta name="zeal-web">`
    /// the website puts in its page or not.
    pub fn detect(tauri: bool, web_meta: bool) -> Self {
        match (tauri, web_meta) {
            (true, _) => Backend::Tauri,
            (false, true) => Backend::Web,
            (false, false) => Backend::Mock,
        }
    }
}

thread_local! {
    // A native build (the tests) has no page to look at: it plays the mock.
    static BACKEND: Backend = if cfg!(target_arch = "wasm32") {
        Backend::detect(tauri::is_tauri(), has_web_meta())
    } else {
        Backend::Mock
    };
}

/// This page's backend, detected once.
pub fn get() -> Backend {
    BACKEND.with(|backend| *backend)
}

/// Returns true when commands and events go to the [mock](crate::mock), as under `trunk serve`.
pub fn is_mock() -> bool {
    get() == Backend::Mock
}

/// Returns true on a page the website served.
pub fn is_web() -> bool {
    get() == Backend::Web
}

/// Whether this page may change things ([`writes`]), which never changes while it is up: a
/// sign-out reloads it. The browser mock plays a viewer with `?viewer`.
pub fn can_write() -> bool {
    let viewer = cfg!(target_arch = "wasm32") && is_mock() && crate::mock::plays_viewer();
    writes(get(), web::is_admin()) && !viewer
}

/// Whether a page on `backend` may change things: anywhere but in a website session that is
/// not an admin's (`admin`). The UI only hides what it may not do: the server is the gate.
pub fn writes(backend: Backend, admin: bool) -> bool {
    backend != Backend::Web || admin
}

/// Whether a gap marker in a log batch on `backend` is worth a `log_history` read for its lines.
/// On the desktop the stream skipped lines the node's ring still holds. The website's page reads
/// the log by `log_history` already, so its gap marker means the ring lost the lines: the read
/// would bring back up to 256 KiB the page has, and nothing else.
pub fn fills_log_gaps(backend: Backend) -> bool {
    backend != Backend::Web
}

fn has_web_meta() -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.query_selector("meta[name=\"zeal-web\"]").ok())
        .is_some_and(|meta| meta.is_some())
}

/// Invokes a command with its argument object. [`api`](crate::api) answers the mock's first.
pub async fn invoke_raw(cmd: &str, args: &JsValue) -> Result<JsValue, JsValue> {
    match get() {
        Backend::Web => web::invoke(cmd, args).await,
        Backend::Tauri | Backend::Mock => tauri::invoke_raw(cmd, args).await,
    }
}

/// Calls `handler` with `{payload}` at each `event`, for the rest of the page's life.
pub async fn listen_raw(event: &str, handler: &js_sys::Function) -> Result<(), JsValue> {
    match get() {
        Backend::Web => {
            web::listen(event, handler);
            Ok(())
        }
        Backend::Tauri | Backend::Mock => tauri::listen_raw(event, handler).await.map(drop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_websites_page_leaves_log_gaps_unfilled() {
        assert!(fills_log_gaps(Backend::Tauri));
        assert!(fills_log_gaps(Backend::Mock));
        assert!(!fills_log_gaps(Backend::Web));
    }

    #[test]
    fn tauri_wins_then_the_websites_page() {
        assert_eq!(Backend::detect(true, false), Backend::Tauri);
        assert_eq!(Backend::detect(true, true), Backend::Tauri);
        assert_eq!(Backend::detect(false, true), Backend::Web);
        assert_eq!(Backend::detect(false, false), Backend::Mock);
    }

    #[test]
    fn only_a_websites_viewer_may_not_write() {
        for admin in [true, false] {
            assert!(writes(Backend::Tauri, admin));
            assert!(writes(Backend::Mock, admin));
        }
        assert!(writes(Backend::Web, true));
        assert!(!writes(Backend::Web, false));
    }
}
