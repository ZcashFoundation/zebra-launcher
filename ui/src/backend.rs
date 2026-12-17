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
    static BACKEND: Backend = Backend::detect(tauri::is_tauri(), has_web_meta());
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
    fn tauri_wins_then_the_websites_page() {
        assert_eq!(Backend::detect(true, false), Backend::Tauri);
        assert_eq!(Backend::detect(true, true), Backend::Tauri);
        assert_eq!(Backend::detect(false, true), Backend::Web);
        assert_eq!(Backend::detect(false, false), Backend::Mock);
    }
}
