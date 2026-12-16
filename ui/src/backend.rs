//! Which backend the UI talks to: Tauri's in the Tauri webview, the [mock](crate::mock) otherwise.

/// Returns true when commands and events go to the [mock](crate::mock) backend: outside the
/// Tauri webview, as under `trunk serve`.
pub fn is_mock() -> bool {
    !crate::tauri::is_tauri()
}
