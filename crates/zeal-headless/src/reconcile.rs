//! SIGHUP (docs/HEADLESS.md, "Reloading"): the config is read again and applied to the running
//! Zeal as a start applies it to `launcher.json` ([`Headless::reconcile`]), through the registry:
//! a node the file drops is removed with its folder kept, one whose ports changed is stopped
//! meanwhile and started on them, one whose program alone changed is restarted on it, a node
//! follow mode made that the file names becomes the file's, and a new one is added and started.
//! The settings go through the settings actor, whose watch the Notifier reads.

use std::sync::Arc;

use launcher_core::{
    nodes::{NodeError, NodeSpec},
    registry::NodeHandle,
    supervisor::StartOptions,
    zeal::Zeal,
};
use launcher_types::{NodeUpdate, Settings};
use tokio::{signal::unix::Signal, task::JoinSet};

use crate::config::{self, Config};

/// Reads the config again at each SIGHUP and applies it. One that cannot be read or applied is
/// logged, and the one before stays.
pub async fn on_sighup(zeal: Zeal, mut config: Arc<Config>, mut hup: Signal) {
    while hup.recv().await.is_some() {
        tracing::info!("SIGHUP: reading the config again");
        let path = config.path.clone();
        let next = tokio::task::spawn_blocking(move || config::load(&path)).await;
        let applied = match next.map_err(|err| err.to_string()).flatten() {
            Ok(next) if next.data_dir != config.data_dir => {
                Err("a new data_dir takes a restart".into())
            }
            Ok(next) => apply(&zeal, &config, next).await,
            Err(err) => Err(err),
        };
        match applied {
            Ok(next) => config = Arc::new(next),
            Err(err) => tracing::error!(%err, "the config was not applied: the running one stays"),
        }
    }
}

/// Applies `next` over `old`. A node that cannot be added, changed or removed is logged, and
/// the rest still applies. The ports of the nodes removed or moved are free before any node
/// is added or changed.
async fn apply(zeal: &Zeal, old: &Config, next: Config) -> Result<Config, String> {
    let before: Vec<NodeSpec> = zeal.registry.nodes().iter().map(NodeHandle::spec).collect();
    let (mut settings, mut nodes) = (zeal.settings.current(), before.clone());
    next.zeal.reconcile(&mut settings, &mut nodes)?;
    let addr = zeal.settings.current().status_addr;
    let (n, o) = (&next.zeal, &old.zeal);
    if (&n.name, n.revive, n.keep, settings.status_addr) != (&o.name, o.revive, o.keep, addr)
        || (&n.follow, next.geoip) != (&o.follow, old.geoip)
    {
        tracing::warn!(
            "a new name, status_addr, revive, [releases] or [map] geoip waits for a restart"
        );
    }
    // No one else writes the settings in headless.
    let saved = zeal.settings.update(move |current| *current = settings);
    saved.await.map_err(|err| err.to_string())?;
    // The nodes the file drops are removed, and those whose ports change stopped, side by side
    // and first, so that another node may take their ports in this reload.
    let mut removals = JoinSet::new();
    for gone in before
        .iter()
        .filter(|old| !nodes.iter().any(|n| n.id == old.id))
    {
        let (registry, id) = (zeal.registry.clone(), gone.id.clone());
        removals.spawn(async move { (registry.remove(&id, false).await, id) });
    }
    let (mut changes, mut stops) = (Vec::new(), JoinSet::new());
    for spec in nodes {
        let Some(was) = before.iter().find(|old| old.id == spec.id) else {
            changes.push(Change {
                spec,
                update: None,
                stopped: false,
            });
            continue;
        };
        // A node follow mode made is the file's once the file names it.
        if (was.from_file, was.followed) != (spec.from_file, spec.followed)
            && let Err(err) = zeal.registry.set_from_file(&spec.id).await
        {
            tracing::warn!(node = %spec.id, %err, "the config names the node, but it stays as it was");
        }
        let program = (was.program != spec.program).then(|| spec.program.clone());
        let ports = (!same_ports(was, &spec)).then(|| spec.ports.clone());
        let stopped = ports.is_some();
        if program.is_none() && !stopped {
            continue;
        }
        if let (true, Ok(node)) = (stopped, zeal.registry.node(&spec.id)) {
            stops.spawn(async move { (node.supervisor.stop().await, node.id) });
        }
        let update = NodeUpdate {
            program,
            ports,
            ..NodeUpdate::default()
        };
        changes.push(Change {
            spec,
            update: Some(update),
            stopped,
        });
    }
    while let Some(Ok((removed, node))) = removals.join_next().await {
        match removed {
            Ok(_) => {
                tracing::info!(%node, "removed: the config no longer names it; its folder stays")
            }
            Err(err) => tracing::warn!(%node, %err, "the config no longer names it, but it stays"),
        }
    }
    while let Some(Ok((stopped, node))) = stops.join_next().await {
        if let Err(err) = stopped {
            tracing::warn!(%node, %err, "the node did not stop for its new ports");
        }
    }
    // A change refused for a port that another one frees is tried again, while each round makes
    // one: a node may take the ports of one that comes later in the list.
    let mut pending = changes;
    loop {
        let (tried, mut refused) = (pending.len(), Vec::new());
        for change in pending {
            let made = match &change.update {
                None => zeal.registry.add_spec(change.spec.clone()).await,
                Some(update) => zeal.registry.update(&change.spec.id, update.clone()).await,
            };
            match made {
                Err(err @ (NodeError::PortTaken { .. } | NodeError::PortInUse { .. })) => {
                    refused.push((change, err))
                }
                made => finish(zeal, &change, made.map(drop)),
            }
        }
        if refused.is_empty() || refused.len() == tried {
            for (change, err) in refused {
                finish(zeal, &change, Err(err));
            }
            return Ok(next);
        }
        pending = refused.into_iter().map(|(change, _)| change).collect();
    }
}

/// A node of the file to add (no `update`) or change, and whether it was stopped for its new
/// ports.
struct Change {
    spec: NodeSpec,
    update: Option<NodeUpdate>,
    stopped: bool,
}

/// Starts the node `change` added or changed: one with only a new program is restarted, and one
/// stopped for its new ports starts, on its old ones if the change was refused.
fn finish(zeal: &Zeal, change: &Change, made: Result<(), NodeError>) {
    let id = &change.spec.id;
    if let Err(err) = &made {
        tracing::warn!(node = %id, %err, "the config's change was not made");
        if !change.stopped {
            return;
        }
    }
    match zeal.registry.node(id) {
        Ok(node) => start(
            node,
            zeal.settings.current(),
            change.update.is_some() && !change.stopped,
        ),
        Err(err) => tracing::warn!(node = %id, %err, "the node is gone"),
    }
}

/// The same ports for each role, in any order.
fn same_ports(a: &NodeSpec, b: &NodeSpec) -> bool {
    a.ports.len() == b.ports.len() && a.ports.iter().all(|port| b.ports.contains(port))
}

/// Starts `node`, or restarts it, in a task: a start waits for the node's RPC.
pub fn start(node: NodeHandle, settings: Settings, restart: bool) {
    tokio::spawn(async move {
        let started = match restart {
            true => node.restart(&settings).await,
            false => node.start(&settings, StartOptions::default()).await,
        };
        if let Err(err) = started {
            let what = if restart { "restart" } else { "start" };
            tracing::warn!(node = %node.id, %err, "the node did not {what}");
        }
    });
}
