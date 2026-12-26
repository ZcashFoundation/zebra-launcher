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
/// loaded goes to `loaded` at once, even while an earlier reload still applies (its nodes take
/// their stop grace), so the website's tokens change before a new data_dir or the nodes can hold
/// them up; `applied` gets it once its settings keys applied, before its nodes wait on their
/// stops, so the website refuses changing them from then on. Reloads apply one at a time, each
/// the newest file loaded. One that cannot be read or applied is logged, and the one before
/// stays. The keys that wait for a restart are compared with the config Zeal started with,
/// which `applied` holds when this is called, and the status address it serves.
pub async fn on_sighup(
    zeal: Zeal,
    hup: Signal,
    loaded: watch::Sender<Arc<Config>>,
    applied: watch::Sender<Arc<Config>>,
) {
    let owns = applied.clone();
    let started = Arc::new(Started {
        config: Arc::clone(&applied.borrow()),
        status_addr: zeal.settings.current().status_addr,
    });
    let apply = |_old: Arc<Config>, next| {
        let (zeal, owns, started) = (zeal.clone(), owns.clone(), Arc::clone(&started));
        async move { apply(&zeal, &started, next, &owns).await }
    };
    reload(hup, loaded, applied, apply).await
}

/// [`on_sighup`], with `apply` the change of the running config.
async fn reload<F, A>(
    mut hup: Signal,
    loaded: watch::Sender<Arc<Config>>,
    applied: watch::Sender<Arc<Config>>,
    mut apply: F,
) where
    F: FnMut(Arc<Config>, Arc<Config>) -> A,
    A: Future<Output = Result<Arc<Config>, String>>,
{
    let path = applied.borrow().path.clone();
    // The newest file read, for the applier: one read while it applies replaces any before it.
    let (files, mut newest) = watch::channel(None::<Arc<Config>>);
    let reads = async move {
        while hup.recv().await.is_some() {
            tracing::info!("SIGHUP: reading the config again");
            let path = path.clone();
            let next = tokio::task::spawn_blocking(move || config::load(&path)).await;
            match next.map_err(|err| err.to_string()).flatten() {
                Ok(next) => {
                    let next = Arc::new(next);
                    let old = loaded.send_replace(Arc::clone(&next));
                    if (&old.web.admin, &old.web.viewer) != (&next.web.admin, &next.web.viewer) {
                        tracing::info!("web: tokens reloaded");
                    }
                    files.send_replace(Some(next));
                }
                Err(err) => {
                    tracing::error!(%err, "the config was not applied: the running one stays")
                }
            }
        }
    };
    let applies = async move {
        while newest.changed().await.is_ok() {
            let Some(next) = Option::clone(&newest.borrow_and_update()) else {
                continue;
            };
            let config = Arc::clone(&applied.borrow());
            let outcome = if next.data_dir == config.data_dir {
                apply(config, next).await
            } else {
                let dir = next.data_dir.display();
                Err(format!("a new data_dir, {dir}, waits for a restart"))
            };
            match outcome {
                Ok(next) => {
                    applied.send_replace(next);
                    tracing::info!("SIGHUP: config applied");
                }
                Err(err) => {
                    tracing::error!(%err, "the config was not applied: the running one stays")
                }
            }
        }
    };
    tokio::join!(reads, applies);
}

/// The file's keys, over the settings as the actor holds them then: a key the website set
/// that the file leaves out stays. A list without nodes has none to refuse.
async fn file_keys(settings: &SettingsHandle, file: Arc<Config>) -> Result<(), String> {
    let saved = settings.update(move |current| {
        let _ = file.zeal.reconcile(current, &mut Vec::new());
    });
    saved.await.map(drop).map_err(|err| err.to_string())
}

/// What the running Zeal started with: the keys that wait for a restart are compared with it.
struct Started {
    config: Arc<Config>,
    status_addr: Option<std::net::SocketAddr>,
}

/// Applies `next`, sending it to `owns` once its settings keys applied: what it names
/// is the file's on the website from then on. A node that cannot be added, changed or removed is
/// logged, and the rest still applies. The ports of the nodes removed or moved are free before
/// any node is added or changed.
async fn apply(
    zeal: &Zeal,
    started: &Started,
    next: Arc<Config>,
    owns: &watch::Sender<Arc<Config>>,
) -> Result<Arc<Config>, String> {
    let before: Vec<NodeSpec> = zeal.registry.nodes().iter().map(NodeHandle::spec).collect();
    let (mut settings, mut nodes) = (zeal.settings.current(), before.clone());
    next.zeal.reconcile(&mut settings, &mut nodes)?;
    // Refused as `check` and a start refuse it, before any of the file goes live.
    next.zeal.check_baseline(&nodes)?;
    // Against what runs, not the file applied last: a key changed by an earlier reload still
    // waits, and one changed back no longer does.
    let (old, addr) = (&started.config, started.status_addr);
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
    owns.send_replace(Arc::clone(&next));
    tracing::info!("SIGHUP: the file's settings apply; its nodes follow");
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
                runs: true,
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
        // Before the stop below takes a scheduled revive or a restart's start.
        let node = zeal.registry.node(&spec.id).ok();
        let runs = node.as_ref().is_some_and(NodeHandle::will_run);
        if let (true, Some(node)) = (stopped, node) {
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
            runs,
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

/// A node of the file to add (no `update`) or change, whether it was stopped for its new
/// ports, and whether it starts once changed: a new node, or one that ran or would have run
/// before the reload ([`NodeHandle::will_run`]: a revive scheduled, or a restart under way).
struct Change {
    spec: NodeSpec,
    update: Option<NodeUpdate>,
    stopped: bool,
    runs: bool,
}

/// Starts the node `change` added or changed, if it ran before: one with only a new program is
/// restarted, and one stopped for its new ports starts, on its old ones if the change was
/// refused. A node stopped before the reload keeps its changes and stays stopped.
fn finish(zeal: &Zeal, change: &Change, made: Result<(), NodeError>) {
    let id = &change.spec.id;
    if let Err(err) = &made {
        tracing::warn!(node = %id, %err, "the config's change was not made");
        if !change.stopped {
            return;
        }
    }
    if !change.runs {
        return;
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

    /// One permit for the tests that raise SIGHUP. A signal goes to the whole process, and
    /// tokio's signal registry is global, so each test's listener takes every SIGHUP of the
    /// process: under libtest's threads (`cargo test`), one test's signals would start extra
    /// reloads in the other. Each holds the permit from before its listener to its end, so they
    /// run one after the other there too. Under nextest each test has its own process anyway.
    /// Every SIGHUP a test raises is taken in before it goes on, so none is left for the next.
    static SIGHUP_TESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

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
    /// A SIGHUP while an earlier reload still applies (a removed node's stop takes its grace)
    /// reads the file and publishes it to `loaded` at once, so a rotated token ends the leaked
    /// one's sessions then, not once the earlier reload's nodes stopped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sighup_publishes_its_file_while_an_earlier_reload_still_applies() {
        use std::time::Duration;

        use nix::sys::signal::{Signal::SIGHUP, raise};
        use tokio::{
            signal::unix::{SignalKind, signal},
            sync::Semaphore,
            time::timeout,
        };

        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("headless.toml");
        let data = format!("data_dir = {:?}\n", dir.path().display().to_string());
        let write = |geoip: bool| {
            let text = format!("{data}[map]\ngeoip = {geoip}\n");
            std::fs::write(&path, text).expect("the test's folder is writable");
        };
        write(false);
        let first = Arc::new(config::load(&path).expect("the file keeps the rules"));
        let (loaded, mut newest) = watch::channel(Arc::clone(&first));
        let (applied, running) = watch::channel(first);
        // Each apply waits on a gate that never opens: the first reload never finishes.
        let gate = Arc::new(Semaphore::new(0));
        let apply = move |_old, next| {
            let gate = Arc::clone(&gate);
            async move {
                let _ = gate.acquire().await;
                Ok(next)
            }
        };
        let _alone = SIGHUP_TESTS.acquire().await.expect("never closed");
        let hup = signal(SignalKind::hangup()).expect("the test can take SIGHUP");
        let reloads = tokio::spawn(reload(hup, loaded, applied, apply));
        let published = Duration::from_secs(10);

        raise(SIGHUP).expect("the test can raise SIGHUP");
        let first = timeout(published, newest.changed()).await;
        assert!(
            matches!(first, Ok(Ok(()))),
            "the first reload publishes its file"
        );
        assert!(!newest.borrow().geoip);

        write(true);
        raise(SIGHUP).expect("the test can raise SIGHUP");
        let second = timeout(published, newest.changed()).await;
        assert!(
            matches!(second, Ok(Ok(()))),
            "the second reload publishes its file while the first still applies"
        );
        assert!(newest.borrow().geoip);
        assert!(!running.has_changed().expect("the reloads hold `applied`"));
        reloads.abort();
    }

    /// SIGHUPs while a reload applies coalesce: the next apply takes the newest file read, not
    /// each in turn, and `applied` ends at it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sighups_during_a_reload_coalesce_into_the_newest_file() {
        use std::time::Duration;

        use nix::sys::signal::{Signal::SIGHUP, raise};
        use tokio::{
            signal::unix::{SignalKind, signal},
            sync::{Semaphore, mpsc},
            time::timeout,
        };

        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("headless.toml");
        let data = format!("data_dir = {:?}\n", dir.path().display().to_string());
        // Each file has its own name, so the third is told from the first, whose geoip it has.
        let write = |name: &str, geoip: bool| {
            let text = format!("{data}name = {name:?}\n[map]\ngeoip = {geoip}\n");
            std::fs::write(&path, text).expect("the test's folder is writable");
        };
        write("zero", false);
        let zero = Arc::new(config::load(&path).expect("the file keeps the rules"));
        let (loaded, mut newest) = watch::channel(Arc::clone(&zero));
        let (applied, mut running) = watch::channel(zero);
        // Each apply says which file it got, then waits for a permit of its own.
        let gate = Arc::new(Semaphore::new(0));
        let (seen, mut got) = mpsc::unbounded_channel::<Arc<Config>>();
        let apply = {
            let gate = Arc::clone(&gate);
            move |_old, next: Arc<Config>| {
                let (gate, seen) = (Arc::clone(&gate), seen.clone());
                async move {
                    let _ = seen.send(Arc::clone(&next));
                    gate.acquire().await.expect("the gate stays open").forget();
                    Ok(next)
                }
            }
        };
        let _alone = SIGHUP_TESTS.acquire().await.expect("never closed");
        let hup = signal(SignalKind::hangup()).expect("the test can take SIGHUP");
        let reloads = tokio::spawn(reload(hup, loaded, applied, apply));
        let limit = Duration::from_secs(10);
        let name_geoip = |c: &Config| (c.zeal.name.clone(), c.geoip);

        write("one", false);
        raise(SIGHUP).expect("the test can raise SIGHUP");
        let first = timeout(limit, got.recv())
            .await
            .expect("the first apply starts");
        let first = first.expect("the reloads hold the sender");
        assert_eq!(name_geoip(&first), ("one".into(), false));
        // Published before it went to the applier.
        assert_eq!(
            name_geoip(&newest.borrow_and_update()),
            ("one".into(), false)
        );

        // Two more, each read and published before the next, while the first still waits.
        for (name, geoip) in [("two", true), ("three", false)] {
            write(name, geoip);
            raise(SIGHUP).expect("the test can raise SIGHUP");
            let read = timeout(limit, newest.changed()).await;
            assert!(matches!(read, Ok(Ok(()))), "{name} is read");
            assert_eq!(
                name_geoip(&newest.borrow_and_update()),
                (name.into(), geoip)
            );
        }
        assert!(!running.has_changed().expect("the reloads hold `applied`"));

        gate.add_permits(1);
        let second = timeout(limit, got.recv())
            .await
            .expect("the next apply starts");
        let second = second.expect("the reloads hold the sender");
        assert_eq!(
            name_geoip(&second),
            ("three".into(), false),
            "two is skipped"
        );
        gate.add_permits(1);
        let done = timeout(limit, running.wait_for(|c| c.zeal.name == "three")).await;
        assert!(
            matches!(done, Ok(Ok(_))),
            "`applied` ends at the third file"
        );
        let third = got.try_recv().map(|c| name_geoip(&c));
        assert!(third.is_err(), "no third apply: {third:?}");
        reloads.abort();
    }
}
