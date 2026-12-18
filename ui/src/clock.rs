//! Wall-clock helpers. `SystemTime::now()` panics on `wasm32-unknown-unknown`, so the current
//! time comes from JavaScript's `Date`.

use std::{
    sync::atomic::{AtomicI64, Ordering::Relaxed},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use wasm_bindgen::JsValue;

/// How far the website's server clock is ahead of the browser's, in ms; 0 off the website.
static OFFSET_MS: AtomicI64 = AtomicI64::new(0);

/// The current time, from `Date.now()`, plus the website's [offset](set_offset).
pub fn now() -> SystemTime {
    // Both casts are exact far below 2^53 ms; the second saturates a time before 1970 to 1970.
    let millis = js_sys::Date::now() + OFFSET_MS.load(Relaxed) as f64;
    UNIX_EPOCH + Duration::from_millis(millis as u64)
}

/// Sets how far the website's server clock is ahead of the browser's, in ms.
pub fn set_offset(millis: i64) {
    OFFSET_MS.store(millis, Relaxed);
}

/// The page's monotonic clock, `performance.now()`: the time since the page loaded. It stops
/// while the computer sleeps on Linux and macOS, and counts the sleep on Windows.
pub fn mono() -> Duration {
    let millis = web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |performance| performance.now());
    Duration::try_from_secs_f64(millis / 1000.0).unwrap_or_default()
}

/// The current time as an ISO 8601 UTC string, such as `2026-10-23T18:35:01.937Z`.
pub fn now_iso() -> String {
    js_sys::Date::new_0().to_iso_string().into()
}

/// `time` as an ISO 8601 UTC string, like [`now_iso`].
pub fn iso(time: SystemTime) -> String {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as f64)
        .unwrap_or(0.0);
    js_sys::Date::new(&JsValue::from_f64(millis))
        .to_iso_string()
        .into()
}

/// `time` in the user's locale, such as `23/10/2026, 18:35:01`.
pub fn local_string(time: SystemTime) -> String {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as f64)
        .unwrap_or(0.0);
    js_sys::Date::new(&JsValue::from_f64(millis))
        .to_locale_string("default", &JsValue::UNDEFINED)
        .into()
}

/// Waits for `millis` milliseconds.
pub async fn sleep(millis: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, millis);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}
