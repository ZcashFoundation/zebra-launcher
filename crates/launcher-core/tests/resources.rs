//! The ResourceHub against `fake-zebrad`'s process trees, through the supervisor's probe, on
//! Linux, macOS and Windows.
//!
//! On Unix a reaped child's CPU reaches its parent's rollup; on Windows the job keeps the CPU of
//! every process ever in it, and members have no parent links. On Linux the hub takes each
//! run's final reading while the supervisor holds the exited fake unreaped. Every wait is
//! bounded, so a hang fails fast instead of stalling the test run. Also the volume read of a
//! data folder whose chain is linked to another folder.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::time::Duration;

#[cfg(windows)]
use launcher_core::pidfile;
use launcher_core::{
    firstrun,
    nodes::NodeSpec,
    resources::{self, platform_reader},
    supervisor::{self, SupervisorHandle},
};
use launcher_types::{Network, NodeResources, Platform, ProcessUsage};
use tokio::sync::watch;

#[path = "support/helpers.rs"]
mod support;
use support::{LIMIT, fake_zebrad_command, fast_supervisor_config, within, within_limit};

/// The hub's interval in these tests.
const INTERVAL: Duration = Duration::from_millis(200);

/// Whether members name their parent: on Unix, not on Windows, where the job's list is the tree.
const PARENT_LINKS: bool = cfg!(unix);

/// Whether a child that has exited stays a member until it is reaped: a zombie on Unix keeps
/// its final times, while Windows lists no process that has exited.
const EXITED_ARE_LISTED: bool = cfg!(unix);

/// fake-zebrad as the OS names it.
const FAKE_NAME: &str = if cfg!(windows) {
    "fake-zebrad.exe"
} else {
    "fake-zebrad"
};

struct Live {
    _dir: tempfile::TempDir,
    handle: SupervisorHandle,
    samples: watch::Receiver<Option<NodeResources>>,
    /// The last sample of each run whose sample the hub withdrew.
    #[cfg(target_os = "linux")]
    ended: watch::Receiver<Option<NodeResources>>,
}

impl Live {
    /// fake-zebrad with `env`, on a config in a directory on the build's disk (a tmpfs `/tmp`
    /// would not count written bytes), sampled by a hub of its own every `interval`, which
    /// takes each run's final reading as a node's runtime has it do.
    async fn start(env: &[(&str, &str)], interval: Duration) -> Live {
        Self::start_with(env, interval, |_| {}).await
    }

    /// Like [`Live::start`], with the supervisor's configuration changed by `configure`.
    async fn start_with(
        env: &[(&str, &str)],
        interval: Duration,
        configure: impl FnOnce(&mut supervisor::SupervisorConfig),
    ) -> Live {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
        let config = dir.path().join("zebrad.toml");
        std::fs::write(&config, "[network]\nnetwork = \"Regtest\"\n").expect("write config");
        let mut command = fake_zebrad_command("ok", &config);
        command
            .env
            .extend(env.iter().map(|(key, value)| (key.into(), value.into())));
        let hub = resources::spawn_hub(platform_reader(), interval);
        let spec = watch::channel(NodeSpec::first(Network::Mainnet)).1;
        let registration = hub.register(spec);
        let mut config = fast_supervisor_config(command);
        config.final_readings = Some(registration.final_readings());
        configure(&mut config);
        let handle = supervisor::spawn(config).expect("supervisor");
        #[cfg(target_os = "linux")]
        let ended = registration.ended();
        let samples = registration.track(handle.watch_probe());
        within(handle.start()).await.expect("start");
        Live {
            _dir: dir,
            handle,
            samples,
            #[cfg(target_os = "linux")]
            ended,
        }
    }

    /// The first sample for which `done` holds, within `limit`; every sample on the way is
    /// passed to `seen`.
    async fn until(
        &mut self,
        limit: Duration,
        what: &str,
        mut seen: impl FnMut(&NodeResources),
        mut done: impl FnMut(&NodeResources) -> bool,
    ) -> NodeResources {
        within_limit(limit, what, async {
            loop {
                if let Some(sample) = self.samples.borrow_and_update().clone() {
                    seen(&sample);
                    if done(&sample) {
                        return sample;
                    }
                }
                self.samples
                    .changed()
                    .await
                    .expect("the hub runs while it tracks the node");
            }
        })
        .await
    }

    async fn stop(self) {
        within(self.handle.shutdown()).await.expect("shutdown");
    }
}

/// Whether `member` is the console host Windows may run for a console program started without
/// a window, as Zeal starts zebrad. It can be a member of the job; these tests leave it out.
fn console_host(member: &ProcessUsage) -> bool {
    cfg!(windows) && member.name.eq_ignore_ascii_case("conhost.exe")
}

/// The tree's processes as the tests count them: without a console host.
fn tree(sample: &NodeResources) -> Vec<&ProcessUsage> {
    sample
        .members
        .iter()
        .filter(|member| !console_host(member))
        .collect()
}

/// The root's own CPU, its children's excluded, and a console host's.
fn root_cpu(sample: &NodeResources) -> f64 {
    let host: f64 = sample
        .members
        .iter()
        .filter(|member| console_host(member))
        .map(|member| member.cpu_secs)
        .sum();
    sample.members.first().map_or(0.0, |root| root.cpu_secs) + host
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_thread_shows_as_cpu() {
    let mut live = Live::start(&[("FAKE_ZEBRAD_BURN_MS", "1500")], INTERVAL).await;
    let mut busiest = 0.0_f64;
    let sample = live
        .until(
            LIMIT,
            "1.5 s of spinning",
            |sample| busiest = busiest.max(sample.cpu_cores.unwrap_or(0.0)),
            |sample| sample.cpu_secs >= 0.8,
        )
        .await;
    assert_eq!(sample.platform, resources::platform());
    assert_eq!(tree(&sample).len(), 1, "{sample:?}");
    let root = &sample.members[0];
    assert_eq!(Some(root.pid), live.handle.status().pid);
    assert_eq!(root.parent, None);
    assert_eq!(root.name, FAKE_NAME);
    if sample.platform == Platform::Windows {
        assert_eq!(root.threads, None, "threads are not read on Windows");
    } else {
        assert!(
            root.threads.unwrap_or(0) >= 2,
            "the spinning thread: {root:?}"
        );
    }
    assert!(sample.descriptors.unwrap_or(0) > 0);
    assert!(busiest > 0.3, "some interval was busy: {busiest}");
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_memory_shows_with_its_peak() {
    let mut live = Live::start(&[("FAKE_ZEBRAD_ALLOC_MB", "128")], INTERVAL).await;
    let sample = live
        .until(
            LIMIT,
            "128 MiB resident",
            |_| {},
            |sample| sample.memory_bytes >= 100 << 20,
        )
        .await;
    assert!(
        sample.peak_memory_bytes >= sample.memory_bytes,
        "{sample:?}"
    );
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn written_bytes_count_from_the_spawn() {
    let mut live = Live::start(&[("FAKE_ZEBRAD_WRITE_MB", "32")], INTERVAL).await;
    let sample = live
        .until(
            LIMIT,
            "32 MiB written",
            |_| {},
            |sample| sample.written_bytes.unwrap_or(0) >= 32_000_000,
        )
        .await;
    assert!(sample.read_bytes.is_some(), "{sample:?}");
    live.stop().await;
}

/// Waits until the child shows up and is gone again, and checks that its CPU, still visible
/// while it lived, is in the total once: the root's own time plus the child's. On Windows the
/// child's last interval before its exit may go unseen, while the job's total holds it.
async fn child_is_counted_once(live: &mut Live) -> NodeResources {
    let child = live
        .until(LIMIT, "the child", |_| {}, |sample| tree(sample).len() == 2)
        .await;
    let members = tree(&child);
    let root = members[0].pid;
    let parent = PARENT_LINKS.then_some(root);
    assert_eq!(members[1].parent, parent, "{child:?}");
    let mut child_cpu = members[1].cpu_secs;
    let gone = live
        .until(
            LIMIT,
            "the child to be reaped",
            |sample| {
                if let Some(member) = tree(sample).get(1) {
                    child_cpu = child_cpu.max(member.cpu_secs);
                }
            },
            |sample| tree(sample).len() == 1,
        )
        .await;
    assert!(child_cpu > 0.2, "the child spun: {child_cpu}");
    let rollup = gone.cpu_secs - root_cpu(&gone);
    let unseen = if EXITED_ARE_LISTED {
        0.0
    } else {
        INTERVAL.as_secs_f64()
    };
    assert!(
        rollup > child_cpu - 0.05 && rollup < child_cpu + unseen + 0.05,
        "the child's {child_cpu} s are counted once: the total holds {rollup} s beside the root's own"
    );
    gone
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_counts_while_it_lives_and_after_it_is_reaped() {
    let mut live = Live::start(&[("FAKE_ZEBRAD_CHILD", "busy")], INTERVAL).await;
    let child = live
        .until(LIMIT, "the child", |_| {}, |sample| tree(sample).len() == 2)
        .await;
    assert_eq!(tree(&child)[1].name, FAKE_NAME);
    child_is_counted_once(&mut live).await;
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_in_a_session_of_its_own_is_a_member() {
    let mut live = Live::start(&[("FAKE_ZEBRAD_CHILD", "session")], INTERVAL).await;
    let sample = live
        .until(LIMIT, "the child", |_| {}, |sample| tree(sample).len() == 2)
        .await;
    // On Unix by its parent link; on Windows, where the child skips `setsid`, by the job.
    let members = tree(&sample);
    let parent = PARENT_LINKS.then_some(members[0].pid);
    assert_eq!(members[1].parent, parent);
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_between_two_samples_is_counted_but_never_listed() {
    let mut live = Live::start(&[("FAKE_ZEBRAD_CHILD", "short")], Duration::from_secs(1)).await;
    let mut most = 0;
    let sample = live
        .until(
            LIMIT,
            "three seconds of samples",
            |sample| most = most.max(tree(sample).len()),
            |sample| sample.run_secs >= 3.0,
        )
        .await;
    assert_eq!(most, 1, "the child lived between two samples");
    let rollup = sample.cpu_secs - root_cpu(&sample);
    assert!(
        rollup >= 0.02,
        "its CPU reached the root's rollup: {rollup}"
    );
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_reaped_late_is_counted_once() {
    let mut live = Live::start(&[("FAKE_ZEBRAD_CHILD", "late")], INTERVAL).await;
    // A zombie for 15 s, then reaped.
    child_is_counted_once(&mut live).await;
    live.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn samples_stop_with_the_run_and_start_again_with_the_next() {
    let mut live = Live::start(&[], INTERVAL).await;
    let first = live.until(LIMIT, "a sample", |_| {}, |_| true).await;
    within(live.handle.stop()).await.expect("stop");
    within(async {
        while live.samples.borrow_and_update().is_some() {
            live.samples
                .changed()
                .await
                .expect("the hub runs while it tracks the node");
        }
    })
    .await;
    within(live.handle.start()).await.expect("start again");
    let second = live
        .until(
            LIMIT,
            "the next run's sample",
            |_| {},
            |sample| sample.run != first.run,
        )
        .await;
    assert!(second.run > first.run);
    assert!(
        second.cpu_secs < first.cpu_secs + 5.0,
        "counted from the new spawn"
    );
    live.stop().await;
}

/// The last ≤ 5 s of a run were never sampled (bugs-deferred row 8): here fake-zebrad burns
/// 1.5 s of CPU and writes 32 MiB in its first seconds, and exits 2.5 s after start-up, between
/// the run's first reading, at the spawn, and the first tick, 5 s in. The run's last sample is
/// its final reading, which the hub takes while the supervisor holds the exited fake unreaped:
/// the zombie's times, and the I/O its exit reported.
///
/// The test stands between the supervisor and the hub, and passes the final request on: the
/// hub publishes the final reading before it answers, and the supervisor finalizes the run,
/// which withdraws the sample, only after the answer, so the test reads it in between.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_final_interval_of_a_run_is_counted() {
    let (finals, mut requests) = resources::FinalReadings::channel();
    let mut to_hub = None;
    let mut live = Live::start_with(
        &[
            ("FAKE_ZEBRAD_BURN_MS", "1500"),
            ("FAKE_ZEBRAD_WRITE_MB", "32"),
            ("FAKE_ZEBRAD_EXIT_AFTER_MS", "2500"),
        ],
        resources::INTERVAL,
        |config| to_hub = config.final_readings.replace(finals),
    )
    .await;
    let to_hub = to_hub.expect("the hub's final readings");
    let first = live.until(LIMIT, "a sample", |_| {}, |_| true).await;
    let request = within(requests.recv())
        .await
        .expect("the run's final request");
    assert_eq!(request.run, first.run);
    assert!(
        to_hub.read(request.run, request.io, LIMIT).await,
        "the hub answers"
    );
    let mut last = live
        .samples
        .borrow_and_update()
        .clone()
        .expect("the final reading");
    let _ = request.ack.send(());
    // Whatever the exit drain reads after it can only add.
    within(async {
        loop {
            let sample = live.samples.borrow_and_update().clone();
            let Some(sample) = sample else {
                break;
            };
            last = sample;
            live.samples
                .changed()
                .await
                .expect("the hub runs while it tracks the node");
        }
    })
    .await;
    assert_eq!(last.run, first.run);
    assert!(last.cpu_secs >= 1.4, "the burn is counted: {last:?}");
    assert!(
        last.written_bytes.unwrap_or(0) >= 32 << 20,
        "the write is counted: {last:?}"
    );
    live.stop().await;
}

/// The bridge reads the samples once per tick, every 5 s. A run's final reading is followed
/// within milliseconds by the run's `None`, so both fall between two ticks and the next tick's
/// `resources` holds only the `None`: the tick carries the final reading as the run's last
/// sample (`NodeTick::ended`), with the run's last seconds counted (bugs-deferred row 8).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tick_after_a_run_ended_carries_its_final_reading() {
    use std::sync::Arc;

    use launcher_core::tick::{NodeWatches, TickBuilder};
    use launcher_types::NodeId;

    /// The node list's item: a bare node's watches, without a registry.
    struct Listed(NodeWatches);

    impl From<&Listed> for NodeWatches {
        fn from(node: &Listed) -> Self {
            node.0.clone()
        }
    }

    let mut live = Live::start(
        &[
            ("FAKE_ZEBRAD_BURN_MS", "1500"),
            ("FAKE_ZEBRAD_WRITE_MB", "32"),
            ("FAKE_ZEBRAD_EXIT_AFTER_MS", "2500"),
        ],
        resources::INTERVAL,
    )
    .await;
    let node = NodeWatches {
        id: NodeId::new("zebrad-mainnet").expect("a valid id"),
        serial: 1,
        stats: watch::channel(None).1,
        details: watch::channel(None).1,
        rpc_error: watch::channel(None).1,
        metrics: watch::channel(None).1,
        resources: live.samples.clone(),
        ended: live.ended.clone(),
        logs: watch::channel(launcher_types::LogCounts::default()).1,
    };
    let (_list, nodes) = watch::channel(Arc::new(vec![Listed(node)]));
    let mut builder = TickBuilder::new(nodes, watch::channel(None).1, watch::channel(None).1);
    let first = live.until(LIMIT, "a sample", |_| {}, |_| true).await;
    builder
        .build(false)
        .expect("the first tick carries everything");

    // The run exits 2.5 s in, before the hub's first tick: its final reading, then its end.
    within(async {
        while live.samples.borrow_and_update().is_some() {
            live.samples
                .changed()
                .await
                .expect("the hub runs while it tracks the node");
        }
    })
    .await;
    let tick = builder.build(false).expect("the run ended");
    let node = &tick.nodes[0];
    assert_eq!(node.resources, Some(None), "the run is over");
    let last = node
        .ended
        .clone()
        .flatten()
        .expect("the tick carries the run's last sample");
    assert_eq!(last.run, first.run);
    assert!(last.cpu_secs >= 1.4, "the burn is counted: {last:?}");
    assert!(
        last.written_bytes.unwrap_or(0) >= 32 << 20,
        "the write is counted: {last:?}"
    );
    live.stop().await;
}

/// Windows: the hub holds the run's job only while it reads, and what is left in the job
/// dies when the supervisor finalizes the run (`KILL_ON_JOB_CLOSE`, and the handle's drop).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_job_closes_when_the_run_is_finalized() {
    // A graceful stop: fake-zebrad exits and leaves a grandchild that holds its pipes for 30 s,
    // so the supervisor waits out its exit drain and then finalizes the run.
    let mut live = Live::start_with(
        &[("FAKE_ZEBRAD_LINGER_MS", "30000")],
        Duration::from_millis(50),
        |config| {
            config.command.shutdown_on_stdin_close = true;
            config.exit_drain = Duration::from_millis(1500);
        },
    )
    .await;
    let first = live.until(LIMIT, "a sample", |_| {}, |_| true).await;
    let root = first.members[0].pid;
    let probe = live
        .handle
        .watch_probe()
        .borrow()
        .clone()
        .expect("the run's probe");
    let stop = tokio::spawn({
        let handle = live.handle.clone();
        async move { handle.stop().await }
    });
    // During the exit drain the job holds the grandchild alone.
    let lingering = live
        .until(
            LIMIT,
            "the grandchild",
            |_| {},
            |sample| tree(sample).iter().any(|member| member.pid != root),
        )
        .await;
    let grandchild = tree(&lingering)
        .into_iter()
        .find(|member| member.pid != root)
        .expect("the grandchild")
        .pid;
    within(stop).await.expect("the stop's task").expect("stop");
    // Finalized: closing the job killed the grandchild, long before its 30 s were up.
    within_limit(Duration::from_secs(5), "the grandchild's end", async {
        while pidfile::is_alive(grandchild) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    // A sample read in flight may still hold the job for a moment after the stop: until it
    // lets go, the probe reads the closing job with no members left. Then it reads nothing.
    let err = within_limit(Duration::from_secs(5), "the job to close", async {
        loop {
            match platform_reader().tree(&probe, &[]) {
                Err(err) => break err,
                Ok(reading) => {
                    assert!(reading.members.is_empty(), "{reading:?}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    })
    .await;
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    live.stop().await;
}

/// A node whose `state` is a link to a folder on another disk: the volume read for its chain,
/// `<data folder>/state/state` measured within the data folder as the machine sampler does,
/// names the volume the link leads to and gives that volume's size, not the data folder's
/// name with the other disk's numbers (on Windows, GetVolumePathNameW does not follow the link
/// that GetDiskFreeSpaceExW follows). The link crosses volumes where the temp folder and the
/// build folder are on different disks (a Windows runner's `C:` and `D:`, a tmpfs `/tmp`);
/// elsewhere it stays on one.
#[test]
fn a_chain_linked_to_another_disk_is_read_on_that_disk() {
    let data = tempfile::tempdir().expect("the data folder");
    let other = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("the other disk");
    let link = data.path().join("state");
    #[cfg(unix)]
    std::os::unix::fs::symlink(other.path(), &link).expect("the link");
    #[cfg(windows)]
    if let Err(err) = std::os::windows::fs::symlink_dir(other.path(), &link) {
        // A symbolic link needs Developer Mode or an administrator's rights.
        eprintln!("skipped: cannot create a symbolic link: {err}");
        return;
    }
    let read = firstrun::volume_within(&link.join("state"), data.path()).expect("the chain's");
    let target = firstrun::volume(other.path()).expect("the other disk's volume");
    assert_eq!(
        (read.key.as_str(), read.label.as_str(), read.total),
        (target.key.as_str(), target.label.as_str(), target.total),
        "{read:?} {target:?}"
    );
}
