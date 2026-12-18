//! SIGHUP (docs/HEADLESS.md, "Reloading"): the config is read again and applied to the running
//! Zeal, through the registry and the settings actor, as a start applies it to `launcher.json`.

use std::sync::Arc;

use launcher_core::{
    nodes::{NodeError, NodeSpec},
    registry::NodeHandle,
    settings::SettingsHandle,
    zeal::Zeal,
};
use launcher_types::NodeUpdate;
use tokio::{signal::unix::Signal, sync::watch, task::JoinSet};

use crate::config::{self, Config};

/// Reads the config again at each SIGHUP and applies it over the one `applied` holds. Each file
/// loaded goes to `loaded` at once, so the website's tokens change before a new data_dir or the
/// nodes can hold them up; `applied` gets it once it applied. One that cannot be read or applied
/// is logged, and the one before stays.
pub async fn on_sighup(
    zeal: Zeal,
    mut hup: Signal,
    loaded: watch::Sender<Arc<Config>>,
    applied: watch::Sender<Arc<Config>>,
) {
    while hup.recv().await.is_some() {
        tracing::info!("SIGHUP: reading the config again");
        let config = Arc::clone(&applied.borrow());
        let path = config.path.clone();
        let next = tokio::task::spawn_blocking(move || config::load(&path)).await;
        let outcome = match next.map_err(|err| err.to_string()).flatten().map(Arc::new) {
            Ok(next) => {
                let old = loaded.send_replace(Arc::clone(&next));
                if (&old.web.admin, &old.web.viewer) != (&next.web.admin, &next.web.viewer) {
                    tracing::info!("web: tokens reloaded");
                }
                if next.data_dir == config.data_dir {
                    apply(&zeal, &config, next).await
                } else {
                    let dir = next.data_dir.display();
                    Err(format!("a new data_dir, {dir}, waits for a restart"))
                }
            }
            Err(err) => Err(err),
        };
        match outcome {
            Ok(next) => drop(applied.send_replace(next)),
            Err(err) => tracing::error!(%err, "the config was not applied: the running one stays"),
        }
    }
}

/// The file's keys, over the settings as the actor holds them then: a key the website set
/// that the file leaves out stays. A list without nodes has none to refuse.
async fn file_keys(settings: &SettingsHandle, file: Arc<Config>) -> Result<(), String> {
    let saved = settings.update(move |current| {
        let _ = file.zeal.reconcile(current, &mut Vec::new());
    });
    saved.await.map(drop).map_err(|err| err.to_string())
}

/// Applies `next` over `old`. A node that cannot be added, changed or removed is logged, and
/// the rest still applies. The ports of the nodes removed or moved are free before any node
/// is added or changed.
async fn apply(zeal: &Zeal, old: &Config, next: Arc<Config>) -> Result<Arc<Config>, String> {
    let before: Vec<NodeSpec> = zeal.registry.nodes().iter().map(NodeHandle::spec).collect();
    let (mut settings, mut nodes) = (zeal.settings.current(), before.clone());
    next.zeal.reconcile(&mut settings, &mut nodes)?;
    let addr = zeal.settings.current().status_addr;
    let (n, o) = (&next.zeal, &old.zeal);
    if (&n.name, n.revive, n.keep, settings.status_addr) != (&o.name, o.revive, o.keep, addr)
        || (&n.follow, next.geoip, next.web.serves()) != (&o.follow, old.geoip, old.web.serves())
    {
        tracing::warn!(
            "a new name, status_addr, revive, [releases], [map] geoip, [web] listen, or an \
             admin_token added or removed, waits for a restart"
        );
    }
    file_keys(&zeal.settings, Arc::clone(&next)).await?;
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
        // A node follow mode made is the file's once the file names it, whatever its other
        // changes come to.
        let claim = NodeUpdate {
            from_file: true,
            ..NodeUpdate::default()
        };
        if (was.from_file, was.followed) != (spec.from_file, spec.followed)
            && let Err(err) = zeal.registry.update(&spec.id, claim).await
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
        Ok(node) => node.start_detached(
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

#[cfg(test)]
mod tests {
    use std::task::{Context, Waker};

    use launcher_core::{paths::Paths, settings::SettingsStore};
    use launcher_types::status::Mode;

    use super::*;

    /// A website change the settings actor runs after a reload read the settings, but before the
    /// reload's change, survives it: the reload applies the file's keys over the settings as the
    /// actor holds them, not over a copy. The file's keys still apply.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_website_change_queued_during_a_reload_survives_it() {
        let dir = tempfile::tempdir().expect("a folder");
        let paths = Paths::new(dir.path(), dir.path(), dir.path().join("logs"));
        let settings = SettingsStore::open_in(&paths, None, Mode::Headless)
            .expect("a new folder has no launcher.json to refuse");
        let (before, path) = (settings.current(), dir.path().join("headless.toml"));
        assert!(before.perf.enabled);
        let (data, crawl) = (dir.path().display().to_string(), !before.crawl_network);
        let text = format!("data_dir = {data:?}\n[map]\ncrawl = {crawl}\n");
        std::fs::write(&path, text).expect("the test's folder is writable");
        let file = Arc::new(config::load(&path).expect("the file keeps the rules"));

        // The actor waits for `go` first, with the website's change and then the reload's
        // queued behind it: each sends its change at its first poll.
        let (go, held) = std::sync::mpsc::channel::<()>();
        let mut hold = Box::pin(settings.update(move |_| {
            let _ = held.recv();
        }));
        let mut website = Box::pin(settings.update(|s| s.perf.enabled = false));
        let mut reload = Box::pin(file_keys(&settings, file));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(hold.as_mut().poll(&mut cx).is_pending());
        assert!(website.as_mut().poll(&mut cx).is_pending());
        assert!(reload.as_mut().poll(&mut cx).is_pending());
        go.send(()).expect("the actor waits for `go`");
        hold.await.expect("the test's folder is writable");
        website.await.expect("the test's folder is writable");
        reload.await.expect("the test's folder is writable");
        let after = settings.current();
        assert!(!after.perf.enabled, "the website's change stays");
        assert_eq!(after.crawl_network, crawl, "the file's key applies");
    }
}
