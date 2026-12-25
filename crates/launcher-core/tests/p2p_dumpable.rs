//! Once Network crawling starts, the process is not dumpable, so the kernel writes no core file
//! that would hold the crawl; it stays so after crawling stops, since freed memory can still hold
//! it, and a child started meanwhile is dumpable, as `execve` resets the flag. Zeal's own
//! Resources row still reads its I/O, though the flag gives `/proc/self/io` to root. Off ends
//! every `zeal-p2p*` thread. Its own test binary, since the flag is the process's. Linux only.

#![cfg(target_os = "linux")]

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use launcher_core::geo::GeoView;
use launcher_core::p2p::{self, P2pConfig, P2pInputs};
use launcher_core::process::TreeProbe;
use launcher_core::resources::{Denied, platform_reader};
use launcher_types::map::GeoState;
use nix::sys::prctl::get_dumpable;
use tokio::sync::watch;
use tokio::time::timeout;

/// Set for the child, which then reports its flag.
const CHILD: &str = "ZEAL_P2P_DUMPABLE_CHILD";
const LIMIT: Duration = Duration::from_secs(20);

/// The child that [`the_process_is_not_dumpable_once_crawling_starts`] starts: prints its flag.
#[test]
fn child_prints_its_flag() {
    if std::env::var_os(CHILD).is_some() {
        println!("dumpable={}", get_dumpable().expect("prctl answers"));
    }
}

fn dumpable() -> bool {
    get_dumpable().expect("prctl answers")
}

/// The threads of this process whose name starts with `zeal-p2p`.
fn p2p_threads() -> usize {
    let tasks = std::fs::read_dir("/proc/self/task").expect("Linux lists the threads");
    let name = |task: std::fs::DirEntry| std::fs::read_to_string(task.path().join("comm")).ok();
    let names = tasks.filter_map(|task| name(task.ok()?));
    names.filter(|name| name.starts_with("zeal-p2p")).count()
}

/// The bytes Zeal's own row has written, as the reader reads this process: its open files are
/// counted and nothing is refused.
fn own_row_written() -> u64 {
    let pid = std::process::id();
    let probe = TreeProbe {
        run: 0,
        pid,
        spawned_at: SystemTime::now(),
        spawned: Instant::now(),
    };
    let reading = platform_reader().tree(&probe, &[]).expect("a reading");
    assert_eq!(reading.denied, Denied::default(), "the OS refused nothing");
    let me = reading.members.iter().find(|member| member.id.pid == pid);
    let me = me.expect("this process roots its own tree");
    assert!(me.descriptors.is_some_and(|open| open > 0), "{me:?}");
    me.written.expect("Zeal's own I/O is read")
}

#[tokio::test]
async fn the_process_is_not_dumpable_once_crawling_starts() {
    assert!(dumpable());
    let (on, on_rx) = watch::channel(false);
    let (_own, own) = watch::channel(Arc::default());
    let absent = GeoView {
        state: GeoState::Absent,
        table: None,
    };
    let (_geo, geo) = watch::channel(absent);
    let inputs = P2pInputs {
        on: on_rx,
        own,
        geo,
        counters: Arc::default(),
        restarts: Arc::default(),
    };
    let config = P2pConfig {
        seeders: Vec::new(),
        ..P2pConfig::default()
    };
    let mut handle = p2p::spawn(inputs, config);

    on.send_replace(true);
    let running = timeout(LIMIT, handle.view.wait_for(|view| view.is_some())).await;
    drop(
        running
            .expect("the thread publishes")
            .expect("the supervisor runs"),
    );
    assert!(!dumpable(), "not dumpable while crawling");
    assert_eq!(p2p_threads(), 1);
    let exe = std::env::current_exe().expect("this test binary");
    let child = Command::new(exe)
        .args(["child_prints_its_flag", "--exact", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .expect("the child runs");
    let printed = String::from_utf8_lossy(&child.stdout);
    assert!(printed.contains("dumpable=true"), "{printed}");
    // 1 MiB dirtied on a disk that counts it (a tmpfs `/tmp` would not) shows in Zeal's row.
    let before = own_row_written();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("tempdir");
    std::fs::write(dir.path().join("written"), vec![1u8; 1 << 20]).expect("a write");
    let written = own_row_written().saturating_sub(before);
    assert!(written >= 1 << 20, "Zeal's row wrote {written} B of 1 MiB");

    on.send_replace(false);
    let stopped = timeout(LIMIT, handle.view.wait_for(|view| view.is_none())).await;
    drop(
        stopped
            .expect("off joins the thread")
            .expect("the supervisor runs"),
    );
    assert!(!dumpable(), "freed memory can still hold the crawl");
    assert_eq!(p2p_threads(), 0, "the thread is joined");
}
