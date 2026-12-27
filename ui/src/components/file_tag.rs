//! The "set in headless.toml" tag beside a field the website shows read-only because
//! `headless.toml` owns it ([`FileOwns`](launcher_types::web::FileOwns), docs/WEB.md).

use leptos::prelude::*;

/// The tag's words.
pub const FILE_TAG: &str = "set in headless.toml";

/// The tag, after a field's label or value.
pub fn file_tag() -> impl IntoView {
    view! { <span class="chip chip-muted file-tag">{FILE_TAG}</span> }
}
