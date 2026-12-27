//! The Zeal user interface: a client-side rendered Leptos app that trunk builds to
//! WebAssembly and Tauri serves from `ui/dist`, as zeal-headless's website does too.
//!
//! The crate also compiles natively so the workspace-wide `cargo clippy` and `cargo test` cover
//! it, including the unit tests of the pure modules (those without views: [`format`],
//! [`insights`], [`charts`], [`log_view`] and the rest); the native binary does nothing.

#![forbid(unsafe_code)]
// Natively nothing mounts the app, so most of it is unused there.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

mod api;
mod app;
mod backend;
mod charts;
mod clipboard;
mod clock;
mod config_editor;
mod config_form;
mod config_view;
mod format;
mod grafana_url;
mod health;
mod herd_view;
mod insights;
mod log_view;
mod machine_history;
mod metrics_history;
mod mock;
mod node_state;
mod node_summary;
mod resource_history;
mod series;
mod stats_history;
mod tauri;
mod theme;
mod update_text;
mod web;

mod components {
    pub mod add_node;
    pub mod config_form_view;
    pub mod file_tag;
    pub mod herd_header;
    pub mod icons;
    pub mod log_insights;
    pub mod nav;
    pub mod node_commands;
    pub mod outcome_note;
    pub mod ports_editor;
    pub mod program_picker;
    pub mod radio_choice;
    pub mod reset_config;
    pub mod rows;
    pub mod sidebar;
    pub mod stale_banner;
    pub mod status_strip;
    pub mod tooltip;
    pub mod transient;
    pub mod typed_confirm;
    pub mod update_mode_choice;
    pub mod updates;
    pub mod zebrad_channel;
}

mod pages {
    pub mod configure;
    pub mod dashboard;
    pub mod docs;
    pub mod first_run;
    pub mod grafana;
    pub mod logs;
    pub mod node_settings;
    pub mod overview;
    pub mod peers;
    pub mod performance;
    pub mod settings;
    pub mod sign_in;
}

// Trunk does not copy files referenced only by CSS @import, so these ship inside the Wasm app.
const CHANNELS_CSS: &str = include_str!("../styles/channels.css");
const DOCS_CSS: &str = include_str!("../styles/docs.css");
const PEERS_CSS: &str = include_str!("../styles/peers.css");

#[cfg(target_arch = "wasm32")]
fn main() {
    console_error_panic_hook::set_once();
    // The website's page mounts once it has read its session (`web::start`). Leptos's executor
    // starts with the first mount, so this runs on wasm-bindgen's.
    if backend::is_web() {
        wasm_bindgen_futures::spawn_local(web::start());
    } else {
        leptos::mount::mount_to_body(app::App);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    println!("The Zeal UI runs in a webview: run `trunk serve` in `ui/` instead.");
}
