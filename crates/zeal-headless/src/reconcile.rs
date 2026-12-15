//! SIGHUP (docs/HEADLESS.md, "Reloading"): the config is read again and applied to the running
//! Zeal as a start applies it to `launcher.json` ([`Config::reconcile`]), through the registry:
//! a node the file drops is removed with its folder kept, a new one is added and started, and one
//! whose program or ports changed is restarted on them. The settings go through the settings
//! actor, whose watch the Notifier reads.

use std::sync::Arc;

use launcher_core::{nodes::NodeSpec, registry::NodeHandle, supervisor::StartOptions, zeal::Zeal};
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
/// the rest still applies.
async fn apply(zeal: &Zeal, old: &Config, next: Config) -> Result<Config, String> {
    let before: Vec<NodeSpec> = zeal.registry.nodes().iter().map(NodeHandle::spec).collect();
    let (mut settings, mut nodes) = (zeal.settings.current(), before.clone());
    next.reconcile(&mut settings, &mut nodes)?;
    let addr = zeal.settings.current().status_addr;
    if (&next.name, next.revive, next.keep, settings.status_addr)
        != (&old.name, old.revive, old.keep, addr)
        || next.follow != old.follow
    {
        tracing::warn!("a new name, status_addr, revive or [releases] waits for a restart");
    }
    // No one else writes the settings in headless.
    let saved = zeal.settings.update(move |current| *current = settings);
    saved.await.map_err(|err| err.to_string())?;
    // Removed first, side by side, so that a new node may take their ports.
    let mut removals = JoinSet::new();
    for gone in before
        .iter()
        .filter(|old| !nodes.iter().any(|n| n.id == old.id))
    {
        let (registry, id) = (zeal.registry.clone(), gone.id.clone());
        removals.spawn(async move { (registry.remove(&id, false).await, id) });
    }
    while let Some(Ok((removed, node))) = removals.join_next().await {
        match removed {
            Ok(_) => {
                tracing::info!(%node, "removed: the config no longer names it; its folder stays")
            }
            Err(err) => tracing::warn!(%node, %err, "the config no longer names it, but it stays"),
        }
    }
    for spec in nodes {
        let (id, was) = (spec.id.clone(), before.iter().find(|old| old.id == spec.id));
        let restart = match was {
            None => zeal.registry.add_spec(spec).await.map(|_| false),
            Some(was) => {
                let program = (was.program != spec.program).then(|| spec.program.clone());
                let ports = (!same_ports(was, &spec)).then(|| spec.ports.clone());
                if program.is_none() && ports.is_none() {
                    continue;
                }
                let update = NodeUpdate {
                    program,
                    ports,
                    ..NodeUpdate::default()
                };
                zeal.registry.update(&id, update).await.map(|_| true)
            }
        };
        match restart.and_then(|restart| Ok((zeal.registry.node(&id)?, restart))) {
            Ok((node, restart)) => start(node, zeal.settings.current(), restart),
            Err(err) => tracing::warn!(node = %id, %err, "the config's change was not made"),
        }
    }
    Ok(next)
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
