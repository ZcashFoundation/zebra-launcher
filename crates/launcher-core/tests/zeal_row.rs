//! Zeal's own row against a real child of this process, on Linux. Its test is alone in its test
//! binary but for one that starts no process: the fakes of other tests in the same binary would
//! be children of this process too, and count in the row while they run.
//!
//! Zeal reaps every node it runs, and the kernel then adds the node's whole CPU time to Zeal's
//! `cutime` and `cstime` and its I/O to Zeal's `/proc/self/io`. Zeal's row must count neither:
//! the hub drops the node's tree from Zeal's reading, zeroes Zeal's rollup, and the reader
//! reads Zeal's I/O from `getrusage(RUSAGE_SELF)`, which leaves out the reaped children.
//!
//! The Recorder also files Zeal's P2P bytes, from the crawler's counters, as the row's `ni` and
//! `no`.

#![cfg(target_os = "linux")]

use std::{
    collections::BTreeSet,
    process::{Command, Stdio},
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use launcher_core::{
    nodes::NodeSpec,
    p2p::P2pCounters,
    paths::Paths,
    peers::Samples,
    process::{InheritNone, TreeProbe},
    recorder::{self, Recorder, RecorderConfig, Sources, ZEAL},
    resources::{self, platform_reader},
};
use launcher_types::{Network, NodeResources, history::Row};
use tokio::sync::watch;

#[path = "support/helpers.rs"]
mod support;
use support::{LIMIT, fake_zebrad, within_limit};

/// The hub's interval here: the child is read several times while it runs.
const INTERVAL: Duration = Duration::from_millis(200);

const MIB: u64 = 1 << 20;

/// The first sample of `rx` that `done` accepts, within [`LIMIT`].
async fn until(
    rx: &mut watch::Receiver<Option<NodeResources>>,
    what: &str,
    done: impl Fn(&NodeResources) -> bool,
) -> NodeResources {
    within_limit(LIMIT, what, async {
        rx.wait_for(|sample| sample.as_ref().is_some_and(&done))
            .await
            .expect("the hub runs")
            .clone()
            .expect("a sample")
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reaped_child_does_not_count_in_zeals_row() {
    let hub = resources::spawn_hub(platform_reader(), INTERVAL, None);
    let mut zeal = hub.zeal();
    let before = until(&mut zeal, "Zeal's first sample", |_| true).await;
    assert_eq!(before.run, 0);
    let written_before = before.written_bytes.expect("Zeal's own I/O is read");

    // A plain child, as Zeal's nodes are, on a disk that counts written bytes (a tmpfs `/tmp`
    // would not). It spins 1.5 s and writes 64 MiB, then runs until it gets SIGTERM.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let config = dir.path().join("zebrad.toml");
    std::fs::write(&config, "[network]\nnetwork = \"Regtest\"\n").expect("write config");
    let mut child = Command::new(fake_zebrad())
        .arg("-c")
        .arg(&config)
        .arg("start")
        .env("FAKE_ZEBRAD_MODE", "ok")
        .env("FAKE_ZEBRAD_BURN_MS", "1500")
        .env("FAKE_ZEBRAD_WRITE_MB", "64")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .inherit_none()
        .spawn()
        .expect("fake-zebrad starts");
    // Tracked as a node is: its tree has its own row.
    let (probe_tx, probe) = watch::channel(Some(TreeProbe {
        run: 1,
        pid: child.id(),
        spawned_at: SystemTime::now(),
        spawned: Instant::now(),
    }));
    let spec = watch::channel(NodeSpec::first(Network::Mainnet)).1;
    let mut node = hub.track(spec, probe, None).0;
    // Its spin is over once its rate falls: it uses 1.5 s of CPU time however loaded the
    // computer is, and Zeal's row must not gain them.
    let lived = until(&mut node, "the child's spin and write", |sample| {
        sample.cpu_secs >= 1.4
            && sample.cpu_cores.is_some_and(|cores| cores < 0.2)
            && sample.written_bytes.unwrap_or(0) >= 64 * MIB
    })
    .await;

    let pid =
        nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("a Unix pid fits in pid_t"));
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).expect("SIGTERM the child");
    let status = within_limit(
        LIMIT,
        "the child's exit",
        tokio::task::spawn_blocking(move || child.wait()),
    )
    .await
    .expect("the wait ends")
    .expect("the child is reaped");
    assert!(status.success(), "{status:?}");
    // As the supervisor does once it has reaped the run.
    probe_tx.send_replace(None);
    // Two readings after the reap, so its departure has settled if it were in the tree.
    let settled = SystemTime::now() + 2 * INTERVAL;
    let after = until(&mut zeal, "Zeal's sample after the reap", |sample| {
        sample.at > settled
    })
    .await;

    let cpu = after.cpu_secs - before.cpu_secs;
    assert!(
        cpu < 1.0,
        "Zeal's row rose by {cpu:.2} CPU-seconds over the life of a child that used {:.2}",
        lived.cpu_secs
    );
    let written = after
        .written_bytes
        .expect("Zeal's own I/O is read")
        .saturating_sub(written_before);
    assert!(
        written < 16 * MIB,
        "Zeal's row rose by {written} written bytes over the life of a child that wrote {:?}",
        lived.written_bytes
    );
}

/// The keys a row is stored under: what a line of the history holds.
fn keys(row: &Row) -> BTreeSet<String> {
    let json = serde_json::to_value(row).expect("a row serializes");
    json.as_object()
        .expect("a row is an object")
        .keys()
        .cloned()
        .collect()
}

#[test]
fn zeals_row_records_its_p2p_bytes_and_nothing_else_new() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    let p2p = Arc::new(P2pCounters::default());
    let sources = Sources {
        nodes: Box::new(Vec::new),
        zeal: watch::Sender::new(None).subscribe(),
        machine: watch::Sender::new(None).subscribe(),
        peers: watch::Sender::new(Samples::default()).subscribe(),
        p2p: Arc::clone(&p2p),
    };
    let config = RecorderConfig::new(Paths::under(dir.path()));
    let mut recorder = Recorder::new(config, recorder::channel().1, sources);
    let latest = recorder.latest();
    let zeal_row = || latest.borrow().get(ZEAL).expect("Zeal has a row").now;
    let t0 = 1_796_817_600;

    // No P2P byte yet, as while crawling never ran: no network, as before.
    recorder.tick_at(UNIX_EPOCH + Duration::from_secs(t0));
    let before = zeal_row();
    assert_eq!((before.net_in, before.net_out), (None, None));

    // The crawler counted bytes: the next row files them from Zeal's start.
    p2p.bytes_in.store(5_000, Relaxed);
    p2p.bytes_out.store(700, Relaxed);
    p2p.dials.store(3, Relaxed);
    recorder.tick_at(UNIX_EPOCH + Duration::from_secs(t0 + 10));
    let after = zeal_row();
    assert_eq!((after.net_in, after.net_out), (Some(5_000), Some(700)));
    let others = Row {
        t: before.t,
        net_in: None,
        net_out: None,
        ..after
    };
    assert_eq!(others, before, "only the time and the bytes changed");
    let new: Vec<String> = keys(&after).difference(&keys(&before)).cloned().collect();
    assert_eq!(new, ["ni", "no"]);
}
