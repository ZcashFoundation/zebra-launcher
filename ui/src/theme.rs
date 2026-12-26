//! Light and dark appearance: resolves the setting against the system preference, applies it
//! to the document, and gives the Zeal settings radios their words.
//!
//! On the desktop the theme is the stored setting. On the website each browser keeps its own
//! in `localStorage` ([`STORED_THEME`]), so a viewer chooses one too and one person's choice
//! does not change everyone's; without one it follows `prefers-color-scheme`, as the sign-in
//! page does.
//!
//! The stylesheet defines every colour as a token on `:root` (the dark set) and redefines them
//! under `:root[data-theme="light"]`, so applying a theme is one attribute on `<html>`.

use launcher_types::Theme;
use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};

use crate::{app::AppState, backend};

/// The `localStorage` key of this browser's theme on the website.
const STORED_THEME: &str = "zeal.theme";

/// A theme by its [`Theme::as_str`] name.
fn parse_theme(name: &str) -> Option<Theme> {
    [Theme::System, Theme::Light, Theme::Dark]
        .into_iter()
        .find(|theme| theme.as_str() == name)
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// This browser's theme on the website, `None` when it has none or storage is unavailable.
pub fn browser_theme() -> Option<Theme> {
    parse_theme(&storage()?.get_item(STORED_THEME).ok().flatten()?)
}

/// Keeps `theme` as this browser's. A failure (storage disabled or full) is ignored: the choice
/// still applies to this page.
pub fn keep_in_browser(theme: Theme) {
    if let Some(storage) = storage() {
        let _ = storage.set_item(STORED_THEME, theme.as_str());
    }
}

/// The label of an appearance, for the Zeal settings radios: three words in a row, which need
/// no explanation.
pub fn theme_text(theme: Theme) -> &'static str {
    match theme {
        Theme::System => "System",
        Theme::Light => "Light",
        Theme::Dark => "Dark",
    }
}

/// Whether the appearance is dark for a setting and the system's preference.
pub fn resolve(theme: Theme, system_prefers_light: bool) -> bool {
    match theme {
        Theme::System => !system_prefers_light,
        Theme::Light => false,
        Theme::Dark => true,
    }
}

/// The `data-theme` value and `<meta name="color-scheme">` content for an appearance.
pub fn scheme_name(dark: bool) -> &'static str {
    if dark { "dark" } else { "light" }
}

/// Follows the appearance for the page's life: this browser's theme on the website, else the
/// stored one, resolved against `prefers-color-scheme`, which is watched for changes. Until the
/// settings load the app follows the system preference.
pub fn init(state: &AppState) {
    let state = *state;
    if backend::is_web() {
        state
            .browser_theme
            .set(Some(browser_theme().unwrap_or_default()));
    }
    let system_prefers_light = watch_system_preference();
    Effect::new(move |_| {
        let theme = state
            .browser_theme
            .get()
            .or_else(|| {
                state
                    .settings
                    .with(|settings| settings.as_ref().map(|s| s.theme))
            })
            .unwrap_or_default();
        let dark = resolve(theme, system_prefers_light.get());
        state.resolved_dark.set(dark);
        apply(dark);
    });
}

/// The website's sign-in page, which has no app under it: this browser's theme, else the
/// system preference.
pub fn init_sign_in() {
    let system_prefers_light = watch_system_preference();
    let theme = browser_theme().unwrap_or_default();
    Effect::new(move |_| apply(resolve(theme, system_prefers_light.get())));
}

/// Whether the system prefers light, followed for the page's life.
fn watch_system_preference() -> RwSignal<bool> {
    let system_prefers_light = RwSignal::new(false);
    if let Some(query) = web_sys::window()
        .and_then(|window| window.match_media("(prefers-color-scheme: light)").ok())
        .flatten()
    {
        system_prefers_light.set(query.matches());
        // The listener lives as long as the page; the closure is deliberately leaked.
        let on_change = Closure::<dyn Fn(web_sys::MediaQueryListEvent)>::new(
            move |event: web_sys::MediaQueryListEvent| system_prefers_light.set(event.matches()),
        );
        let _ =
            query.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
        on_change.forget();
    }
    system_prefers_light
}

/// Sets `data-theme` on `<html>` and the `color-scheme` meta tag, so form controls and
/// scrollbars follow too.
fn apply(dark: bool) {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    if let Some(root) = document.document_element() {
        let _ = root.set_attribute("data-theme", scheme_name(dark));
    }
    if let Ok(Some(meta)) = document.query_selector("meta[name=\"color-scheme\"]") {
        let _ = meta.set_attribute("content", scheme_name(dark));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_follows_the_preference_and_fixed_themes_ignore_it() {
        assert!(resolve(Theme::System, false));
        assert!(!resolve(Theme::System, true));
        assert!(!resolve(Theme::Light, false));
        assert!(!resolve(Theme::Light, true));
        assert!(resolve(Theme::Dark, false));
        assert!(resolve(Theme::Dark, true));
    }

    #[test]
    fn theme_words() {
        assert_eq!(theme_text(Theme::System), "System");
        assert_eq!(theme_text(Theme::Light), "Light");
        assert_eq!(theme_text(Theme::Dark), "Dark");
    }

    #[test]
    fn a_stored_theme_reads_back_by_its_name() {
        for theme in [Theme::System, Theme::Light, Theme::Dark] {
            assert_eq!(parse_theme(theme.as_str()), Some(theme));
        }
        assert_eq!(parse_theme("Dark"), None);
        assert_eq!(parse_theme(""), None);
    }

    #[test]
    fn scheme_names() {
        assert_eq!(scheme_name(true), "dark");
        assert_eq!(scheme_name(false), "light");
    }
}
