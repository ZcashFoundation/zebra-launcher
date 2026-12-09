//! Forwards launcher-core's channels to the webview.
//!
//! The node list and each node's status, statistics, details, metrics and
//! resources change rarely, so every change is emitted as a Tauri event
//! ([`events::NODES`], and for each node [`events::STATUS`],
//! [`events::NODE_STATS`], [`events::NODE_DETAILS`], [`events::METRICS`],
//! [`events::NODE_RESOURCES`] with the node's id in a [`NodeEvent`]); so are
//! the computer's resources, without an id ([`events::MACHINE_RESOURCES`]).
//! Logs can arrive by the thousand per second, so they go through a
//! `tauri::ipc::Channel` in batches, one subscription per node.
//! Each network's herd is an event too ([`events::HERD`]), at most once a second per
//! network.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use launcher_core::{
    herd::{self, HerdHandle},
    registry::{NodeHandle, NodeSummary, RegistryHandle},
    stream::{pump_logs, throttle},
    supervisor::LogSubscription,
};
use launcher_types::{LogLine, MachineResources, NodeEvent, NodeId, NodeInfo, events};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime, async_runtime::JoinHandle, ipc::Channel};
use tokio::sync::watch;

/// Emits [`events::NODES`] now and whenever the nodes' infos change, and
/// each node's events now and on every change, for as long as the node is in
/// the list. A node that leaves, or gets a new id during the first run,
/// takes its forwarders with it.
pub fn forward_nodes<R: Runtime>(app: AppHandle<R>, registry: RegistryHandle) {
    tauri::async_runtime::spawn(forward_list(app.clone(), registry.watch_summaries()));
    tauri::async_runtime::spawn(async move {
        let mut nodes = registry.watch_nodes();
        // The forwarders of each published handle, by its serial.
        let mut running: Vec<(u64, Vec<JoinHandle<()>>)> = Vec::new();
        loop {
            let current = nodes.borrow_and_update().clone();
            running.retain(|(serial, tasks)| {
                let keep = current.iter().any(|node| node.serial == *serial);
                if !keep {
                    for task in tasks {
                        task.abort();
                    }
                }
                keep
            });
            for node in current.iter() {
                if !running.iter().any(|(serial, _)| *serial == node.serial) {
                    running.push((node.serial, forward_node(&app, node)));
                }
            }
            if nodes.changed().await.is_err() {
                return;
            }
        }
    });
}

/// Starts the forwarders of one node's events.
fn forward_node<R: Runtime>(app: &AppHandle<R>, node: &NodeHandle) -> Vec<JoinHandle<()>> {
    use tauri::async_runtime::spawn;
    let id = || node.id.clone();
    vec![
        spawn(forward_watch(
            app.clone(),
            events::STATUS,
            id(),
            node.supervisor.watch_status(),
        )),
        spawn(forward_watch(
            app.clone(),
            events::NODE_STATS,
            id(),
            node.stats.clone(),
        )),
        spawn(forward_watch(
            app.clone(),
            events::NODE_DETAILS,
            id(),
            node.details.clone(),
        )),
        spawn(forward_watch(
            app.clone(),
            events::METRICS,
            id(),
            node.metrics.clone(),
        )),
        spawn(forward_watch(
            app.clone(),
            events::NODE_RESOURCES,
            id(),
            node.resources.clone(),
        )),
    ]
}

/// Emits the list whenever the nodes' infos change; a change of a phase
/// alone travels as that node's `status`.
async fn forward_list<R: Runtime>(
    app: AppHandle<R>,
    mut summaries: watch::Receiver<Vec<NodeSummary>>,
) {
    let mut last: Option<Vec<NodeInfo>> = None;
    loop {
        let infos: Vec<NodeInfo> = summaries
            .borrow_and_update()
            .iter()
            .map(|summary| summary.info.clone())
            .collect();
        if last.as_ref() != Some(&infos) {
            if let Err(err) = app.emit(events::NODES, &infos) {
                tracing::warn!(%err, "could not emit the node list to the UI");
            }
            last = Some(infos);
        }
        if summaries.changed().await.is_err() {
            return;
        }
    }
}

/// The shortest time between two [`events::HERD`] events of one network.
pub const HERD_INTERVAL: Duration = Duration::from_secs(1);

/// Emits [`events::HERD`] with each network's view now and on every change, at most once per
/// [`HERD_INTERVAL`] per network, until its actor ends.
pub fn forward_herd<R: Runtime>(app: AppHandle<R>, herd: &HerdHandle) {
    for network in herd::NETWORKS {
        let app = app.clone();
        tauri::async_runtime::spawn(throttle(herd.watch(network), HERD_INTERVAL, move |view| {
            if let Err(err) = app.emit(events::HERD, view) {
                tracing::warn!(%err, "could not emit herd to the UI");
            }
        }));
    }
}

/// Emits [`events::MACHINE_RESOURCES`] now and on every change (a sample every
/// 5 s), until the sampler ends.
pub fn forward_machine_resources<R: Runtime>(
    app: AppHandle<R>,
    rx: watch::Receiver<Option<MachineResources>>,
) {
    tauri::async_runtime::spawn(forward_value(app, events::MACHINE_RESOURCES, rx));
}

/// Like [`forward_watch`], for a value that carries no node's id.
async fn forward_value<R: Runtime, T: Clone + Serialize>(
    app: AppHandle<R>,
    event: &'static str,
    mut rx: watch::Receiver<T>,
) {
    loop {
        let value = rx.borrow_and_update().clone();
        if let Err(err) = app.emit(event, value) {
            tracing::warn!(%err, event, "could not emit an event to the UI");
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn forward_watch<R: Runtime, T: Clone + Serialize>(
    app: AppHandle<R>,
    event: &'static str,
    node: NodeId,
    mut rx: watch::Receiver<T>,
) {
    loop {
        let value = rx.borrow_and_update().clone();
        let payload = NodeEvent {
            node: node.clone(),
            value,
        };
        if let Err(err) = app.emit(event, payload) {
            tracing::warn!(%err, event, "could not emit an event to the UI");
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Sends the subscription's history, then live lines in batches, to
/// `channel` until the supervisor ends or `generation` moves past `mine`
/// (a newer subscription replaced this one).
pub fn forward_logs(
    subscription: LogSubscription,
    channel: Channel<Vec<LogLine>>,
    generation: Arc<AtomicU64>,
    mine: u64,
) {
    let current = move || generation.load(Ordering::SeqCst) == mine;
    tauri::async_runtime::spawn(async move {
        let send = |batch: Vec<LogLine>| match channel.send(batch) {
            Ok(()) => true,
            Err(err) => {
                tracing::debug!(%err, "log channel closed");
                false
            }
        };
        pump_logs(subscription, send, current, || ()).await;
    });
}
