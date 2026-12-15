//! Zeal logic that does not depend on Tauri.
//!
//! The Tauri app is a thin bridge over this crate: it maps commands and events to
//! the handles exposed here, so everything in this crate is testable with plain
//! `cargo test` against the `fake-zebrad` binary.

pub mod alerts;
pub mod apply;
pub mod clock;
pub mod config;
pub mod diagnostics;
pub mod exit;
mod fetch;
pub mod firstrun;
pub mod follow;
mod fsutil;
pub mod gates;
pub mod geo;
pub mod herd;
pub mod http;
pub mod impls;
pub mod instance;
pub mod log_span;
pub mod logfile;
pub mod logging;
pub mod logs;
pub mod metrics;
pub mod monitor;
pub mod net;
pub mod nodes;
pub mod origins;
pub mod p2p;
pub mod panics;
pub mod paths;
pub mod peers;
pub mod perf;
pub mod pidfile;
pub mod policy;
pub mod process;
pub mod recorder;
pub mod registry;
#[cfg(target_os = "linux")]
pub mod releases;
pub mod resources;
pub mod rpc;
pub mod runtime;
pub mod settings;
pub mod stream;
pub mod supervisor;
pub mod tick;
pub mod updates;
pub mod zeal;
