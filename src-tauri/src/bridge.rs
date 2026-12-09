//! Forwards launcher-core's channels to the webview.
//!
//! The node list and each node's status drive the buttons, so every change
//! is emitted at once as a Tauri event ([`events::NODES`], and for each node
//! [`events::STATUS`] with the node's id in a [`NodeEvent`]). Each node's
//! statistics, details, metrics and resources, the computer's resources and
//! Zeal's own row go out together every 5 s, as one [`events::TICK`] of what
//! changed. Logs can arrive by the thousand per second, so they go through a
//! `tauri::ipc::Channel` in batches, for the one node whose log the UI shows: a new
//! subscription ends the one before ([`RegistryHandle::new_log_subscription`]).
//! Each network's herd is an event too ([`events::HERD`]), at most once a second per
//! network. While the window is hidden ([`Visibility`]) no tick is built, the
//! herd's changes wait and the log channels send nothing; once it is shown, a
//! full tick, the latest herd of each network that changed and, on each log
//! channel that held lines back, those its node's ring still keeps go out at
//! once.

use std::time::Duration;

use launcher_core::{
    herd::{self, HerdHandle},
    registry::{LogTurn, NodeHandle, NodeSummary, RegistryHandle},
    stream::{pump_logs, throttle},
    supervisor::{LogSubscription, SupervisorHandle},
    tick::{TICK_INTERVAL, TickBuilder, Visibility, emit_every},
};
use launcher_types::{LogLine, NodeEvent, NodeId, NodeInfo, events};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime, async_runtime::JoinHandle, ipc::Channel};
use tokio::sync::watch;

use crate::app_state::AppState;

/// Emits [`events::NODES`] now and whenever the nodes' infos change, and
/// each node's [`events::STATUS`] now and on every change, for as long as the
/// node is in the list. A node that leaves, or gets a new id during the first
/// run, takes its forwarder with it.
pub fn forward_nodes<R: Runtime>(app: AppHandle<R>, registry: RegistryHandle) {
    tauri::async_runtime::spawn(forward_list(app.clone(), registry.watch_summaries()));
    tauri::async_runtime::spawn(async move {
        let mut nodes = registry.watch_nodes();
        // The status forwarder of each published handle, by its serial.
        let mut running: Vec<(u64, JoinHandle<()>)> = Vec::new();
        loop {
            let current = nodes.borrow_and_update().clone();
            running.retain(|(serial, task)| {
                let keep = current.iter().any(|node| node.serial == *serial);
                if !keep {
                    task.abort();
                }
                keep
            });
            for node in current.iter() {
                if !running.iter().any(|(serial, _)| *serial == node.serial) {
                    running.push((node.serial, forward_status(&app, node)));
                }
            }
            if nodes.changed().await.is_err() {
                return;
            }
        }
    });
}

/// Starts the forwarder of one node's status.
fn forward_status<R: Runtime>(app: &AppHandle<R>, node: &NodeHandle) -> JoinHandle<()> {
    tauri::async_runtime::spawn(forward_watch(
        app.clone(),
        events::STATUS,
        node.id.clone(),
        node.supervisor.watch_status(),
    ))
}

/// Emits [`events::TICK`] every [`TICK_INTERVAL`] with what changed since
/// the previous one, the first at once with everything, and nothing when
/// nothing changed; until the registry ends. Nothing while the window is
/// hidden, and everything at once each time it is said to be shown
/// ([`emit_every`]).
pub fn forward_ticks<R: Runtime>(app: AppHandle<R>, state: &AppState, visibility: &Visibility) {
    let builder = TickBuilder::new(
        state.registry.watch_nodes(),
        state.machine.clone(),
        state.zeal.clone(),
    );
    tauri::async_runtime::spawn(emit_every(
        builder,
        TICK_INTERVAL,
        visibility.watch(),
        move |tick| {
            if let Err(err) = app.emit(events::TICK, tick) {
                tracing::warn!(%err, "could not emit a tick to the UI");
            }
        },
    ));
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
/// [`HERD_INTERVAL`] per network, until its actor ends. A change while the window is hidden
/// waits, and the latest goes out once it is shown ([`throttle`]).
pub fn forward_herd<R: Runtime>(app: AppHandle<R>, herd: &HerdHandle, visibility: &Visibility) {
    for network in herd::NETWORKS {
        let app = app.clone();
        tauri::async_runtime::spawn(throttle(
            herd.watch(network),
            HERD_INTERVAL,
            visibility.watch(),
            move |view| {
                if let Err(err) = app.emit(events::HERD, view) {
                    tracing::warn!(%err, "could not emit herd to the UI");
                }
            },
        ));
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
/// `channel` until the supervisor ends. Once `turn` is no longer current (a
/// newer subscription replaced this one, or the UI shows no node's log), it
/// ends at once, with no line to send too ([`LogTurn::replaced`]), and lets go
/// of `channel` and its JavaScript callback, as [`pump_logs`] does. While
/// `visible` says the window is hidden it sends nothing, and once it is shown,
/// the lines it held back that `supervisor`'s ring still keeps
/// ([`SupervisorHandle::history_since`]).
pub fn forward_logs(
    subscription: LogSubscription,
    supervisor: SupervisorHandle,
    visible: watch::Receiver<bool>,
    channel: Channel<Vec<LogLine>>,
    turn: LogTurn,
) {
    let replaced = turn.clone().replaced();
    let current = move || turn.is_current();
    // Its only error is a supervisor that is gone, whose feed closes too.
    let history = move |since| {
        let supervisor = supervisor.clone();
        async move { supervisor.history_since(since).await.unwrap_or_default() }
    };
    tauri::async_runtime::spawn(async move {
        let send = |batch: Vec<LogLine>| match channel.send(batch) {
            Ok(()) => true,
            Err(err) => {
                tracing::debug!(%err, "log channel closed");
                false
            }
        };
        pump_logs(
            subscription,
            visible,
            history,
            send,
            current,
            replaced,
            || (),
        )
        .await;
    });
}
