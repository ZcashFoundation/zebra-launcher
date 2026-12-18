//! The state shared by commands, bridges and the exit flow.
//!
//! Everything here is a cheap, cloneable handle: the actors own the mutable
//! state, so there are no locks. Each node's own handles (supervisor,
//! monitors, gates) are in the registry, found by id.

use std::{
    ops::Deref,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use launcher_core::{
    exit::ExitGuard, firstrun::LegacyLocations, instance::InstanceLock, paths::Paths,
    registry::NodeHandle, zeal::Zeal,
};
use launcher_types::NodeId;

/// Managed with `app.manage` once startup succeeds. [`Zeal`]'s handles are read through it.
#[derive(Clone, Debug)]
pub struct AppState {
    /// The launcher's file layout.
    pub paths: Paths,
    pub core: Zeal,
    /// Makes the exit flow run once.
    pub exit: Arc<ExitGuard>,
    /// Set once the tray icon exists and a second launch can reach this Zeal
    /// (on Linux, over the session D-Bus), so closing the window may hide it
    /// instead of quitting: the window can come back even where the desktop
    /// draws no icon.
    pub tray_ready: Arc<AtomicBool>,
    /// Held for as long as Zeal runs, so a second Zeal refuses to start;
    /// `None` when the lock file could not be used.
    pub instance: Option<InstanceLock>,
}

impl Deref for AppState {
    type Target = Zeal;

    fn deref(&self) -> &Zeal {
        &self.core
    }
}

impl AppState {
    pub fn new(paths: Paths, core: Zeal, instance: Option<InstanceLock>) -> Self {
        let (exit, tray_ready) = (Arc::default(), Arc::default());
        Self {
            paths,
            core,
            exit,
            tray_ready,
            instance,
        }
    }

    /// The node with `id`, or the message for the UI.
    pub fn node(&self, id: &NodeId) -> Result<NodeHandle, String> {
        self.registry.node(id).map_err(|err| err.to_string())
    }

    /// The first node: the one the first run sets up.
    pub fn first_node(&self) -> Result<NodeHandle, String> {
        self.registry
            .first()
            .ok_or_else(|| "Zeal has no node".to_string())
    }
}

/// zebrad's default cache directory, where an alpha.4 launcher (or a zebrad
/// run by hand) kept its chain state.
pub fn legacy_cache_dir() -> Result<PathBuf, String> {
    LegacyLocations::current()
        .zebra_cache_dir
        .ok_or_else(|| "this system has no default cache directory".to_string())
}
