//! The Linux readers: `/proc` through `std::fs`, and nix's `sysconf` for the clock tick and
//! the CPU count. No `unsafe`.
//!
//! A tree reading scans every `/proc/<pid>/stat` for the pid, parent, group and start time,
//! picks the members ([`fold::select`]), then reads each member's `stat`, `status`, `io` and
//! `fd` directory in tree order. Reading a parent before its children means a reap between the
//! two reads can hide the child's time for one reading, which the fold absorbs, but never
//! counts it twice. A [`Reader::trees`] call reads all its trees from one scan, and lists the
//! `fd` directories only for the requests that ask for them.
//!
//! A member's start is dated from the boot time read when the reader was made, so a step of
//! the wall clock, which moves the kernel's btime, never moves it. A new run's root is checked
//! against btime as it reads at the scan, since the supervisor dated the spawn on the wall
//! clock as it read then.
//!
//! Zeal's own tree, whose probe names this process, has a root no run spawned, taken as it
//! is, and that root's I/O leaves out what Zeal's reaped children did ([`own_io`]).

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    slice,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use nix::{
    errno::Errno,
    sys::resource::{UsageWho, getrusage},
    unistd::{SysconfVar, sysconf},
};

use super::{
    Denied, Identity, MachineCpu, MachineReader, MachineReading, MemberReading, Reader,
    TreeReading, TreeRequest, clean_name,
    fold::{self, ProcEntry},
    procfs,
};
use crate::process::TreeProbe;

/// How far the root's start may be from the spawn the supervisor saw: `btime` is in whole
/// seconds, and the supervisor reads its clock just after the spawn.
const ROOT_START_TOLERANCE: Duration = Duration::from_secs(5);

/// Reads process trees and the computer from `/proc`.
pub(super) struct LinuxReader {
    /// USER_HZ: the unit of the times in `stat`, 100 on the usual kernels.
    ticks_per_sec: u64,
    /// The boot time on the wall clock, in whole seconds since 1970, from `/proc/stat` when the
    /// reader was made: every member's `started_at` counts from it. `None` when it could not
    /// be read then: no tree is read.
    btime: Option<u64>,
    /// The scans of `/proc` so far.
    #[cfg(test)]
    scans: std::sync::atomic::AtomicU32,
}

impl LinuxReader {
    pub(super) fn new() -> Self {
        Self::with_boot(btime(&mut Vec::new()).ok())
    }

    fn with_boot(btime: Option<u64>) -> Self {
        let ticks_per_sec = sysconf(SysconfVar::CLK_TCK)
            .ok()
            .flatten()
            .and_then(|ticks| u64::try_from(ticks).ok())
            .filter(|&ticks| ticks > 0)
            .unwrap_or(100);
        LinuxReader {
            ticks_per_sec,
            btime,
            #[cfg(test)]
            scans: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn secs(&self, ticks: u64) -> f64 {
        ticks as f64 / self.ticks_per_sec as f64
    }

    fn since_boot(&self, ticks: u64) -> Duration {
        let whole = ticks / self.ticks_per_sec;
        let part = ticks % self.ticks_per_sec;
        Duration::from_secs(whole) + Duration::from_nanos(part * 1_000_000_000 / self.ticks_per_sec)
    }

    /// The root on the run's first reading: the process with the probe's pid, if it started
    /// within [`ROOT_START_TOLERANCE`] of the spawn. A pid already reused by then fails it.
    fn root_at_spawn(
        &self,
        entries: &[ProcEntry],
        probe: &TreeProbe,
        btime: u64,
    ) -> Option<Identity> {
        let entry = entries.iter().find(|entry| entry.pid == probe.pid)?;
        let started = UNIX_EPOCH + Duration::from_secs(btime) + self.since_boot(entry.start);
        let skew = match started.duration_since(probe.spawned_at) {
            Ok(after) => after,
            Err(before) => before.duration(),
        };
        (skew <= ROOT_START_TOLERANCE).then_some(Identity {
            pid: entry.pid,
            start: entry.start,
        })
    }

    /// Every process on the computer, from one [`scan`]; tests count the scans.
    fn processes(&self, buf: &mut Vec<u8>) -> io::Result<Vec<ProcEntry>> {
        #[cfg(test)]
        self.scans
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        scan(buf)
    }

    /// Reads the tree `request` names among `entries`, the processes of one scan, counting the
    /// open files when it asks. `btime_now` keeps btime as `/proc/stat` gives it at this scan,
    /// read at most once for all its trees.
    fn read_tree(
        &self,
        entries: &[ProcEntry],
        request: &TreeRequest,
        btime_now: &mut Option<u64>,
        buf: &mut Vec<u8>,
    ) -> io::Result<TreeReading> {
        let TreeRequest {
            probe,
            sticky,
            descriptors,
            exclude,
        } = request;
        // No node has Zeal's pid: nodes are its children.
        let own_process = probe.pid == std::process::id();
        let root = match sticky.iter().find(|id| id.pid == probe.pid) {
            Some(&root) => Some(root),
            // Zeal's own process was spawned by no run: it is the root as it is.
            None if own_process => {
                entries
                    .iter()
                    .find(|entry| entry.pid == probe.pid)
                    .map(|entry| Identity {
                        pid: entry.pid,
                        start: entry.start,
                    })
            }
            // A new run's root is checked against the spawn, which the supervisor dated on the
            // wall clock as it read then: after a clock step only btime as it reads now agrees.
            None => self.root_at_spawn(entries, probe, read_once(btime_now, buf)?),
        };
        // Members are dated from the boot time read when the reader was made, so a clock
        // step does not move their start.
        let btime = self.btime.ok_or_else(|| {
            io::Error::other("/proc/stat's btime was unreadable when the reader was made")
        })?;
        // Zeal's group is not its own: a shell's pipeline, such as `| tee`, shares it.
        let group = if own_process { 0 } else { probe.pid };
        // An excluded process is no member, and its children, whose parent is then none,
        // are not reached either.
        let kept: Vec<ProcEntry>;
        let entries = if exclude.is_empty() {
            entries
        } else {
            kept = (entries.iter())
                .filter(|entry| !exclude.contains(&entry.pid))
                .copied()
                .collect();
            &kept
        };
        let ids = fold::select(entries, group, root, sticky);
        let at = SystemTime::now();
        let mono = Instant::now();
        let mut denied = Denied::default();
        let mut members = Vec::with_capacity(ids.len());
        for id in ids {
            let dir = PathBuf::from(format!("/proc/{}", id.pid));
            if let Some(member) =
                self.read_member(&dir, id, btime, *descriptors, buf, &mut denied)?
            {
                members.push(member);
            }
        }
        if own_process && let Some(own) = members.iter_mut().find(|member| Some(member.id) == root)
        {
            // Its `io` counts the reaped nodes' I/O too: read it apart without theirs. `None`
            // keeps the fold's last figures.
            let io = own_io();
            own.read = io.map(|(read, _)| read);
            own.written = io.map(|(_, written)| written);
        }
        // With the open files: a node can raise its own limit after its first reading.
        let root = root.filter(|root| *descriptors && members.iter().any(|m| m.id == *root));
        let fd_limit = root.and_then(|root| open_files_limit(root.pid, buf));
        Ok(TreeReading {
            at,
            mono,
            members,
            denied,
            job: None,
            fd_limit,
        })
    }

    /// Reads one member from `dir`, its `/proc/<pid>`, listing its `fd` directory only when
    /// `descriptors` is set. `None` when it is gone, or its pid names another process now.
    fn read_member(
        &self,
        dir: &Path,
        id: Identity,
        btime: u64,
        descriptors: bool,
        buf: &mut Vec<u8>,
        denied: &mut Denied,
    ) -> io::Result<Option<MemberReading>> {
        match read_into(&dir.join("stat"), buf) {
            Ok(()) => {}
            Err(err) if gone(&err) => return Ok(None),
            Err(err) => return Err(err),
        }
        let stat = procfs::parse_stat(buf).ok_or_else(|| malformed(dir, "stat"))?;
        // Reaped since the scan, or its pid names another process now.
        if stat.reaped() || stat.starttime != id.start {
            return Ok(None);
        }
        let (name, memory, peak) = match read_into(&dir.join("status"), buf) {
            // A zombie or a process that is exiting has no memory lines: it holds none.
            Ok(()) => {
                let status = procfs::parse_status(buf);
                (status.name, Some(status.rss.unwrap_or(0)), status.hwm)
            }
            Err(err) if gone(&err) => return Ok(None),
            Err(err) if refused(&err) => {
                denied.memory = true;
                (None, None, None)
            }
            Err(err) => return Err(err),
        };
        // Allowed only for the same user's dumpable processes. A process that is exiting, or a
        // zombie, has no memory map left, and the kernel then gives its `io` and `fd` to root:
        // that is no refusal of the field. It holds no files, and its last I/O counts stay in
        // the fold. A kernel built without CONFIG_TASK_IO_ACCOUNTING has no `io` file at all: a
        // process still there with the same start time keeps its other fields.
        let io = match read_into(&dir.join("io"), buf) {
            Ok(()) => Some(procfs::parse_io(buf).ok_or_else(|| malformed(dir, "io"))?),
            Err(err) if gone(&err) && !still_there(dir, id, buf) => return Ok(None),
            Err(err) if gone(&err) => None,
            // Zeal's own, root's once Network crawling has made the process not dumpable:
            // `read_tree` reads Zeal's I/O apart ([`own_io`]).
            Err(err) if refused(&err) && id.pid == std::process::id() => None,
            Err(err) if refused(&err) => {
                denied.io |= !exiting(dir, buf);
                None
            }
            Err(err) => return Err(err),
        };
        // Not listed: no count, and no refusal either.
        let descriptors = match descriptors.then(|| fs::read_dir(dir.join("fd"))) {
            None => None,
            Some(Ok(entries)) => Some(u32::try_from(entries.count()).unwrap_or(u32::MAX)),
            Some(Err(err)) if gone(&err) => return Ok(None),
            Some(Err(err)) if refused(&err) => {
                if exiting(dir, buf) {
                    Some(0)
                } else {
                    denied.descriptors = true;
                    None
                }
            }
            Some(Err(err)) => return Err(err),
        };
        let name = clean_name(name.as_deref().unwrap_or(&stat.comm));
        Ok(Some(MemberReading {
            id,
            ppid: stat.ppid,
            name,
            started_at: UNIX_EPOCH + Duration::from_secs(btime) + self.since_boot(stat.starttime),
            cpu_own: self.secs(stat.utime + stat.stime),
            cpu_rollup: self.secs(stat.cutime + stat.cstime),
            memory,
            peak,
            committed: None,
            read: io.map(|io| io.read_bytes),
            // Net of the writes it cancelled. The kernel charges a cancel to the process that
            // truncated, which may not be the writer, so this can fall or bottom out at 0; the
            // fold's published total never falls.
            written: io.map(|io| io.write_bytes.saturating_sub(io.cancelled_write_bytes)),
            cancelled: io.map(|io| io.cancelled_write_bytes),
            threads: Some(stat.threads),
            descriptors,
        }))
    }
}

/// Reads `path` into `buf`, replacing what it held.
fn read_into(path: &Path, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.clear();
    fs::File::open(path)?.read_to_end(buf)?;
    Ok(())
}

/// The soft limit of open files of the process `pid`, from at most 4 KiB of its `limits`.
fn open_files_limit(pid: u32, buf: &mut Vec<u8>) -> Option<u32> {
    buf.clear();
    let file = fs::File::open(format!("/proc/{pid}/limits")).ok()?;
    file.take(4096).read_to_end(buf).ok()?;
    procfs::parse_open_files_limit(buf)
}

/// The process exited between the scan and the read.
fn gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(Errno::ESRCH as i32)
}

/// EACCES or EPERM: the field is not ours to read.
fn refused(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
}

/// Whether `dir` still holds the process `id`: its `stat` reads, with the same start time, and
/// its parent is not reaping it.
fn still_there(dir: &Path, id: Identity, buf: &mut Vec<u8>) -> bool {
    read_into(&dir.join("stat"), buf).is_ok()
        && procfs::parse_stat(buf).is_some_and(|stat| !stat.reaped() && stat.starttime == id.start)
}

/// Whether the process in `dir` has lost its memory map: it is exiting, or a zombie. Its
/// `status` then has no memory lines, and its `io` and `fd` belong to root.
fn exiting(dir: &Path, buf: &mut Vec<u8>) -> bool {
    match read_into(&dir.join("status"), buf) {
        Ok(()) => procfs::parse_status(buf).rss.is_none(),
        Err(err) => gone(&err),
    }
}

fn malformed(dir: &Path, file: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}/{file} is not in the expected format", dir.display()),
    )
}

/// The boot time, from `/proc/stat`.
fn btime(buf: &mut Vec<u8>) -> io::Result<u64> {
    read_into(Path::new("/proc/stat"), buf)?;
    procfs::parse_btime(buf).ok_or_else(|| malformed(Path::new("/proc"), "stat"))
}

/// Zeal's own bytes read and written, without its reaped children's: `None` when the read
/// fails, or on a kernel without I/O accounting, which gives no process an `io` file.
///
/// A reaped child's I/O counts in its parent's `/proc/<pid>/io`, and Zeal reaps every node.
/// `getrusage(RUSAGE_SELF)` leaves it out: its blocks (bytes ÷ 512, gross of cancelled writes)
/// come from the same counters, summed over the process's threads, exited ones included
/// (`kernel/sys.c`). It needs no `/proc` file either, and `/proc/self/io` is root's to read
/// once Network crawling has made the process not dumpable (MAP.md, "Memory only"). Written
/// is gross, as the blocks are; Zeal's own cancelled writes are about 0, since its logs are
/// append-only.
fn own_io() -> Option<(u64, u64)> {
    // Whether the file exists needs no permission to know.
    if !Path::new("/proc/self/io").exists() {
        return None;
    }
    let usage = getrusage(UsageWho::RUSAGE_SELF).ok()?;
    // A negative count, which the kernel never gives, is 0.
    let bytes = |blocks| u64::try_from(blocks).unwrap_or(0).saturating_mul(512);
    Some((bytes(usage.block_reads()), bytes(usage.block_writes())))
}

/// btime as `/proc/stat` gives it now, kept in `now` after the first read.
fn read_once(now: &mut Option<u64>, buf: &mut Vec<u8>) -> io::Result<u64> {
    if let Some(btime) = *now {
        return Ok(btime);
    }
    let btime = btime(buf)?;
    *now = Some(btime);
    Ok(btime)
}

/// Every process's pid, parent, group and start time. A process that exits during the scan, is
/// being reaped, or whose `stat` does not parse, is left out.
fn scan(buf: &mut Vec<u8>) -> io::Result<Vec<ProcEntry>> {
    let mut entries = Vec::new();
    for dirent in fs::read_dir("/proc")? {
        let Ok(dirent) = dirent else {
            continue;
        };
        let is_pid = dirent
            .file_name()
            .to_str()
            .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()));
        if !is_pid || read_into(&dirent.path().join("stat"), buf).is_err() {
            continue;
        }
        if let Some(stat) = procfs::parse_stat(buf).filter(|stat| !stat.reaped()) {
            entries.push(ProcEntry {
                pid: stat.pid,
                ppid: stat.ppid,
                pgrp: stat.pgrp,
                start: stat.starttime,
            });
        }
    }
    Ok(entries)
}

impl Reader for LinuxReader {
    fn tree(&self, probe: &TreeProbe, sticky: &[Identity]) -> io::Result<TreeReading> {
        let request = TreeRequest {
            probe: probe.clone(),
            sticky: sticky.to_vec(),
            descriptors: true,
            exclude: Vec::new(),
        };
        self.trees(slice::from_ref(&request))
            .pop()
            .expect("`trees` gives one reading per request, and there is one")
    }

    /// Every tree from one scan of `/proc`, which reads one `stat` per process on the
    /// computer: the bulk of a reading's cost. A request's `fd` directories are listed only
    /// when it asks for them. Zeal's own tree takes its root as it is, and its I/O without its
    /// reaped children's ([`own_io`]).
    fn trees(&self, requests: &[TreeRequest]) -> Vec<io::Result<TreeReading>> {
        if requests.is_empty() {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity(4096);
        let entries = match self.processes(&mut buf) {
            Ok(entries) => entries,
            Err(err) => {
                return requests
                    .iter()
                    .map(|_| Err(io::Error::new(err.kind(), err.to_string())))
                    .collect();
            }
        };
        let mut btime_now = None;
        requests
            .iter()
            .map(|request| self.read_tree(&entries, request, &mut btime_now, &mut buf))
            .collect()
    }
}

impl MachineReader for LinuxReader {
    fn machine(&self) -> io::Result<MachineReading> {
        let mut buf = Vec::with_capacity(8192);
        read_into(Path::new("/proc/stat"), &mut buf)?;
        let cpu =
            procfs::parse_cpu_times(&buf).ok_or_else(|| malformed(Path::new("/proc"), "stat"))?;
        read_into(Path::new("/proc/meminfo"), &mut buf)?;
        let memory =
            procfs::parse_meminfo(&buf).ok_or_else(|| malformed(Path::new("/proc"), "meminfo"))?;
        let logical_cpus = sysconf(SysconfVar::_NPROCESSORS_ONLN)
            .ok()
            .flatten()
            .and_then(|cpus| u32::try_from(cpus).ok())
            .filter(|&cpus| cpus > 0)
            .unwrap_or(1);
        Ok(MachineReading {
            at: SystemTime::now(),
            logical_cpus,
            cpu: Some(MachineCpu {
                busy: cpu.busy,
                idle: cpu.idle,
            }),
            memory_total: memory.total,
            memory_available: memory.available,
            swap_total: memory.swap_total,
            swap_used: memory
                .swap_total
                .zip(memory.swap_free)
                .map(|(total, free)| total.saturating_sub(free)),
            commit: None,
            commit_limit: None,
            pressure: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use nix::sys::resource::{Resource, getrlimit};

    use super::*;

    /// This test process's identity.
    fn me() -> Identity {
        let mut buf = Vec::new();
        read_into(Path::new("/proc/self/stat"), &mut buf).expect("own stat");
        let stat = procfs::parse_stat(&buf).expect("parsed");
        Identity {
            pid: stat.pid,
            start: stat.starttime,
        }
    }

    #[test]
    fn reads_this_process() {
        let reader = LinuxReader::new();
        let me = me();
        let probe = TreeProbe {
            run: 1,
            pid: me.pid,
            spawned_at: SystemTime::now(),
            spawned: Instant::now(),
        };
        let reading = reader.tree(&probe, &[me]).expect("a reading");
        let member = reading
            .members
            .iter()
            .find(|member| member.id == me)
            .expect("this process is a member");
        assert!(member.threads.unwrap_or(0) >= 1, "{member:?}");
        assert!(member.memory.unwrap_or(0) > 0, "{member:?}");
        assert!(member.peak >= member.memory, "{member:?}");
        assert!(member.descriptors.unwrap_or(0) > 0, "{member:?}");
        assert!(member.read.is_some(), "our own io is readable: {member:?}");
        assert!(!member.name.is_empty());
        assert_eq!(reading.denied, Denied::default());
        let age = SystemTime::now()
            .duration_since(member.started_at)
            .expect("started in the past");
        assert!(age < Duration::from_secs(24 * 3600), "{age:?}");
    }

    /// Whether this process may read files whatever their mode: root, or any process with
    /// `CAP_DAC_OVERRIDE` or `CAP_DAC_READ_SEARCH` in its effective set.
    fn overrides_file_modes() -> bool {
        let status = fs::read_to_string("/proc/self/status").expect("our own status");
        let effective = status
            .lines()
            .find_map(|line| line.strip_prefix("CapEff:"))
            .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
            .expect("a CapEff line");
        // CAP_DAC_OVERRIDE is bit 1, CAP_DAC_READ_SEARCH bit 2.
        effective & 0b110 != 0
    }

    #[test]
    fn a_kernel_without_io_accounting_keeps_the_member() {
        // A kernel built without CONFIG_TASK_IO_ACCOUNTING has no `io` file for any process.
        // The member is alive, so it stays, with its I/O absent; before, every member of every
        // tree was dropped as gone, and the card showed 0 processes and 0 B.
        let tmp = tempfile::tempdir().expect("temp folder");
        let me = me();
        let dir = tmp.path().join(me.pid.to_string());
        fs::create_dir_all(dir.join("fd")).expect("fd folder");
        fs::write(dir.join("fd/0"), b"").expect("one descriptor");
        for file in ["stat", "status"] {
            let copy = fs::read(Path::new("/proc/self").join(file)).expect("our own file");
            fs::write(dir.join(file), copy).expect("copy");
        }
        let reader = LinuxReader::new();
        let btime = btime(&mut Vec::new()).expect("btime");
        let mut denied = Denied::default();
        let member = reader
            .read_member(&dir, me, btime, true, &mut Vec::new(), &mut denied)
            .expect("a reading")
            .expect("the member is alive");
        assert_eq!((member.read, member.written), (None, None), "{member:?}");
        assert!(member.memory.unwrap_or(0) > 0, "{member:?}");
        assert_eq!(member.descriptors, Some(1), "{member:?}");
        assert!(!member.name.is_empty(), "{member:?}");
        assert_eq!(denied, Denied::default(), "the OS refused nothing");
        // A process that has exited has no folder left: it is gone.
        fs::remove_dir_all(&dir).expect("remove the folder");
        let gone = reader
            .read_member(
                &dir,
                me,
                btime,
                true,
                &mut Vec::new(),
                &mut Denied::default(),
            )
            .expect("a reading");
        assert_eq!(gone, None);
    }

    #[test]
    fn a_member_being_reaped_is_gone() {
        // Another test's child, reaped between the scan and the read of its `stat`, reads `X`
        // with a group of -1: that `stat` failed to parse, and the whole tree's reading failed
        // with it. The member is gone, as it is once its pid is freed.
        let tmp = tempfile::tempdir().expect("temp folder");
        let me = me();
        let dir = tmp.path().join(me.pid.to_string());
        fs::create_dir_all(dir.join("fd")).expect("fd folder");
        let status = fs::read(Path::new("/proc/self/status")).expect("our own status");
        fs::write(dir.join("status"), status).expect("copy");
        fs::write(dir.join("io"), b"read_bytes: 7\nwrite_bytes: 8\n").expect("io");
        let reaped = format!(
            "{} (true) X 0 -1 -1 0 -1 4227084 85 0 0 0 0 0 0 0 20 0 0 0 {} 0 0 0 0 0 0 0 0 0 0 0 0 1 0 0 17 1 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
            me.pid, me.start
        );
        fs::write(dir.join("stat"), reaped).expect("stat");
        let reader = LinuxReader::new();
        let btime = btime(&mut Vec::new()).expect("btime");
        let member = reader.read_member(
            &dir,
            me,
            btime,
            true,
            &mut Vec::new(),
            &mut Denied::default(),
        );
        assert_eq!(member.expect("a reading"), None);
    }

    #[test]
    fn written_is_net_of_cancelled_writes() {
        // Bytes dirtied in a file that is then deleted or truncated before writeback count in
        // `write_bytes` and again in `cancelled_write_bytes`: they never reached the disk. The
        // truncating process is the one charged, so a member's cancelled bytes may exceed its
        // own writes, which must read as nothing written rather than wrap.
        let tmp = tempfile::tempdir().expect("temp folder");
        let me = me();
        let dir = tmp.path().join(me.pid.to_string());
        fs::create_dir_all(dir.join("fd")).expect("fd folder");
        for file in ["stat", "status"] {
            let copy = fs::read(Path::new("/proc/self").join(file)).expect("our own file");
            fs::write(dir.join(file), copy).expect("copy");
        }
        let reader = LinuxReader::new();
        let btime = btime(&mut Vec::new()).expect("btime");
        let read_and_written = |io: &[u8]| {
            fs::write(dir.join("io"), io).expect("io");
            let member = reader
                .read_member(
                    &dir,
                    me,
                    btime,
                    true,
                    &mut Vec::new(),
                    &mut Denied::default(),
                )
                .expect("a reading")
                .expect("the member is alive");
            (member.read, member.written)
        };
        assert_eq!(
            read_and_written(b"read_bytes: 7\nwrite_bytes: 40960\ncancelled_write_bytes: 12288\n"),
            (Some(7), Some(40_960 - 12_288))
        );
        assert_eq!(
            read_and_written(b"read_bytes: 7\nwrite_bytes: 4096\ncancelled_write_bytes: 12288\n"),
            (Some(7), Some(0))
        );
        assert_eq!(
            read_and_written(b"read_bytes: 7\nwrite_bytes: 4096\n"),
            (Some(7), Some(4096))
        );
    }

    #[test]
    fn a_zombie_child_is_no_refused_read() {
        // The kernel gives a zombie's `io` and `fd` to root. Another test's child that has
        // exited and is not reaped yet is a zombie under this process, so `reads_this_process`
        // failed when it counted that as the OS refusing the fields. A process that may
        // override file modes (root, as in a container or under sudo) reads the zombie's
        // `io`, and its `fd` directory is empty.
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("true starts");
        let pid = child.id();
        let stat = PathBuf::from(format!("/proc/{pid}/stat"));
        let mut buf = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(read_into(&stat, &mut buf).is_ok()
            && procfs::parse_stat(&buf).is_some_and(|stat| stat.state == b'Z'))
        {
            assert!(Instant::now() < deadline, "true did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        let me = me();
        let probe = TreeProbe {
            run: 1,
            pid: me.pid,
            spawned_at: SystemTime::now(),
            spawned: Instant::now(),
        };
        let reading = LinuxReader::new().tree(&probe, &[me]);
        child.wait().expect("true is reaped");
        let reading = reading.expect("a reading");
        let zombie = reading
            .members
            .iter()
            .find(|member| member.id.pid == pid)
            .expect("the zombie is a member, by its parent link");
        assert_eq!(zombie.memory, Some(0), "{zombie:?}");
        if !overrides_file_modes() {
            assert_eq!(zombie.read, None, "{zombie:?}");
        }
        assert_eq!(zombie.descriptors, Some(0), "{zombie:?}");
        assert!(
            !reading.denied.io && !reading.denied.descriptors,
            "{:?}",
            reading.denied
        );
    }

    #[test]
    fn the_root_must_have_started_at_the_spawn() {
        let reader = LinuxReader::new();
        let me = me();
        let btime = btime(&mut Vec::new()).expect("btime");
        let entries = [ProcEntry {
            pid: me.pid,
            ppid: 1,
            pgrp: 1,
            start: me.start,
        }];
        let spawned_at = UNIX_EPOCH + Duration::from_secs(btime) + reader.since_boot(me.start);
        let probe = |spawned_at| TreeProbe {
            run: 1,
            pid: me.pid,
            spawned_at,
            spawned: Instant::now(),
        };
        assert_eq!(
            reader.root_at_spawn(&entries, &probe(spawned_at + Duration::from_secs(1)), btime),
            Some(me)
        );
        // A spawn a day later: the process with that pid now is not the one Zeal started.
        assert_eq!(
            reader.root_at_spawn(
                &entries,
                &probe(spawned_at + Duration::from_secs(86_400)),
                btime
            ),
            None
        );
        assert_eq!(reader.root_at_spawn(&[], &probe(spawned_at), btime), None);
    }

    /// A probe of `pid`, spawned now.
    fn probe(pid: u32) -> TreeProbe {
        TreeProbe {
            run: 1,
            pid,
            spawned_at: SystemTime::now(),
            spawned: Instant::now(),
        }
    }

    fn request(probe: &TreeProbe, sticky: &[Identity]) -> TreeRequest {
        TreeRequest {
            probe: probe.clone(),
            sticky: sticky.to_vec(),
            descriptors: true,
            exclude: Vec::new(),
        }
    }

    /// A child of this process, in this process's group, that sleeps until it is killed.
    struct Sleeper(std::process::Child);

    impl Sleeper {
        fn start() -> Self {
            Sleeper(
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .expect("sleep starts"),
            )
        }

        /// A sleeper that leads a process group of its own, as a node does.
        fn leading_its_group() -> Self {
            use std::os::unix::process::CommandExt;
            Sleeper(
                std::process::Command::new("sleep")
                    .arg("60")
                    .process_group(0)
                    .spawn()
                    .expect("sleep starts"),
            )
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The member of `reading` with the pid `pid`.
    fn member(reading: &io::Result<TreeReading>, pid: u32) -> &MemberReading {
        reading
            .as_ref()
            .expect("a reading")
            .members
            .iter()
            .find(|member| member.id.pid == pid)
            .expect("a member with the pid")
    }

    #[test]
    fn trees_share_one_scan() {
        // The scan reads one `stat` per process on the computer, the bulk of a reading: one
        // scan serves every tree of a call. The second tree's root is new, so it is checked
        // against the spawn.
        let reader = LinuxReader::new();
        let me = me();
        let sleeper = Sleeper::start();
        let (mine, its) = (probe(me.pid), probe(sleeper.pid()));
        let readings = reader.trees(&[request(&mine, &[me]), request(&its, &[])]);
        assert_eq!(
            reader.scans.load(Ordering::Relaxed),
            1,
            "two trees, one scan"
        );
        assert_eq!(readings.len(), 2);
        assert_eq!(member(&readings[0], me.pid).id, me);
        assert_eq!(member(&readings[1], sleeper.pid()).ppid, me.pid);
        assert!(reader.trees(&[]).is_empty());
    }

    /// Zeal's own tree leaves out the nodes it names, with their descendants, without
    /// reading them: a node's process is read once, for its own row.
    #[test]
    fn excluded_pids_and_their_descendants_are_not_read() {
        let reader = LinuxReader::new();
        let me = me();
        let (node, other) = (Sleeper::leading_its_group(), Sleeper::leading_its_group());
        let mine = probe(me.pid);
        let excluding = TreeRequest {
            exclude: vec![node.pid()],
            ..request(&mine, &[me])
        };
        let readings = reader.trees(&[excluding]);
        let pids: Vec<u32> = (readings[0].as_ref().expect("a reading").members.iter())
            .map(|member| member.id.pid)
            .collect();
        assert!(!pids.contains(&node.pid()), "{pids:?}");
        assert!(
            pids.contains(&other.pid()) && pids.contains(&me.pid),
            "{pids:?}"
        );
    }

    #[test]
    fn fd_folders_are_listed_only_when_asked() {
        // Listing `/proc/<pid>/fd` is one directory read per member and an entry per open
        // file: the hub asks for it every sixth tick. A tree read without it counts no member's
        // open files, and that is no refusal.
        let reader = LinuxReader::new();
        let me = me();
        let mine = probe(me.pid);
        let unlisted = TreeRequest {
            descriptors: false,
            ..request(&mine, &[me])
        };
        let readings = reader.trees(&[unlisted, request(&mine, &[me])]);
        let skipped = member(&readings[0], me.pid);
        assert_eq!(skipped.descriptors, None, "{skipped:?}");
        assert!(
            skipped.threads.is_some() && skipped.memory.is_some(),
            "{skipped:?}"
        );
        let denied = readings[0].as_ref().expect("a reading").denied;
        assert!(!denied.descriptors, "{denied:?}");
        let listed = member(&readings[1], me.pid);
        assert!(listed.descriptors.unwrap_or(0) > 0, "{listed:?}");
        // The root's soft limit of open files is read with them.
        let (soft, _) = getrlimit(Resource::RLIMIT_NOFILE).expect("this process's limit");
        let limit = |i: usize| readings[i].as_ref().expect("a reading").fd_limit;
        assert_eq!((limit(0), limit(1)), (None, u32::try_from(soft).ok()));
    }

    #[test]
    fn started_at_comes_from_the_btime_read_at_creation() {
        // The kernel derives btime from the wall clock, so a clock step moves it. Read anew
        // for each reading, it moved every member's `started_at` by the step, and the UI's
        // per-process rates took each one for a new process (bugs-deferred row 9). The boot
        // time read when the reader was made dates every reading.
        let btime = btime(&mut Vec::new()).expect("btime");
        let me = me();
        let mine = probe(me.pid);
        let started = |reader: &LinuxReader| member(&reader.tree(&mine, &[me]), me.pid).started_at;
        let reader = LinuxReader::with_boot(Some(btime));
        let first = started(&reader);
        assert_eq!(
            first,
            UNIX_EPOCH + Duration::from_secs(btime) + reader.since_boot(me.start)
        );
        assert_eq!(started(&reader), first, "two reads by one reader");
        let stepped = started(&LinuxReader::with_boot(Some(btime + 1000)));
        assert_eq!(
            stepped.duration_since(first).ok(),
            Some(Duration::from_secs(1000))
        );
    }

    #[test]
    fn a_new_runs_root_is_found_after_a_clock_step() {
        // The supervisor dates a spawn on the wall clock as it reads then. After a step, the
        // boot time read when the reader was made is off by the step, so a new run's root is
        // checked against btime as it reads now; with the old one, no run started after the
        // step would find its root.
        let now = btime(&mut Vec::new()).expect("btime");
        let hour_early = now
            .checked_sub(3600)
            .expect("the computer booted after 1970");
        let reader = LinuxReader::with_boot(Some(hour_early));
        let sleeper = Sleeper::start();
        let its = probe(sleeper.pid());
        let me = me();
        let together = reader.trees(&[request(&probe(me.pid), &[me]), request(&its, &[])]);
        let root = member(&together[1], its.pid);
        assert_eq!(root.ppid, me.pid, "{root:?}");
        // Its start is dated from the boot time the reader keeps, like every member's.
        let early = its.spawned_at.duration_since(root.started_at);
        let early = early.expect("dated an hour before the spawn");
        assert!(
            early.abs_diff(Duration::from_secs(3600)) <= ROOT_START_TOLERANCE,
            "{early:?}"
        );
    }

    #[test]
    fn a_root_dated_long_before_the_spawn_is_measured_for_the_whole_run() {
        // A slow exec (a virus scan of a new zebrad, a stalled disk) dates the root at its
        // fork, more than 5 s before the supervisor dated the spawn, so the spawn check finds
        // no root. The root still leads its group: the run's first reading finds it there, and
        // the fold knows it by its identity from then on.
        let reader = LinuxReader::new();
        let sleeper = Sleeper::leading_its_group();
        let late = TreeProbe {
            spawned_at: SystemTime::now() + Duration::from_secs(10),
            ..probe(sleeper.pid())
        };
        let mut fold = fold::Fold::new(&late, launcher_types::Platform::Linux);
        for reading in 1..=2 {
            let tree = reader.tree(&late, &fold.sticky());
            assert_eq!(
                member(&tree, sleeper.pid()).ppid,
                me().pid,
                "reading {reading}"
            );
            let sample = fold.fold(tree.expect("member found the sleeper in this reading"));
            assert_eq!(sample.processes, 1, "reading {reading}");
        }
    }

    #[test]
    fn zeals_own_root_needs_no_spawn() {
        // Zeal's own process was spawned by no run. A probe dated 1970 fails the spawn check,
        // and a request whose probe names this process still has it as its root, first in
        // tree order, with its I/O read.
        let reader = LinuxReader::new();
        let me = me();
        let mine = TreeProbe {
            spawned_at: UNIX_EPOCH,
            ..probe(me.pid)
        };
        let btime = btime(&mut Vec::new()).expect("btime");
        let entries = [ProcEntry {
            pid: me.pid,
            ppid: 1,
            pgrp: 1,
            start: me.start,
        }];
        assert_eq!(reader.root_at_spawn(&entries, &mine, btime), None);
        let readings = reader.trees(&[request(&mine, &[])]);
        let root = &readings[0].as_ref().expect("a reading").members[0];
        assert_eq!(root.id, me);
        assert!(
            root.read.is_some() && root.written.is_some(),
            "our own io is readable: {root:?}"
        );
    }

    /// Review wave R23: Zeal's own tree took every process in the group with Zeal's pid, so
    /// `zeal-headless run | tee log` from an interactive shell, which puts `tee` in that
    /// group, counted `tee` in Zeal's row. The test runs itself again as a group leader, which
    /// leaves an orphan in its group that is not its descendant, and reads its own tree.
    #[test]
    fn own_tree_leaves_out_a_process_of_its_group_that_is_not_its_descendant() {
        use std::os::unix::process::CommandExt;
        const CHILD: &str = "ZEAL_TEST_OWN_GROUP_CHILD";
        const NAME: &str = "resources::linux::tests::own_tree_leaves_out_a_process_of_its_group_that_is_not_its_descendant";
        if std::env::var_os(CHILD).is_none() {
            let exe = std::env::current_exe().expect("the test binary");
            let output = std::process::Command::new(exe)
                .args(["--exact", NAME, "--test-threads=1"])
                .env(CHILD, "1")
                .process_group(0)
                .output()
                .expect("the test binary runs");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{stdout}");
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }
        // Here, the group leader: `sh` leaves `sleep` in this group and exits.
        let me = me();
        let orphan = std::process::Command::new("sh")
            .args(["-c", "sleep 60 >/dev/null 2>&1 & echo $!"])
            .output()
            .expect("sh runs");
        let orphan: u32 = String::from_utf8_lossy(&orphan.stdout)
            .trim()
            .parse()
            .expect("the orphan's pid");
        let readings = LinuxReader::new().trees(&[request(&probe(me.pid), &[me])]);
        let members: Vec<u32> = (readings[0].as_ref().expect("a reading").members.iter())
            .map(|member| member.id.pid)
            .collect();
        let _ = std::process::Command::new("kill")
            .arg(orphan.to_string())
            .status();
        assert!(members.contains(&me.pid), "{members:?}");
        assert!(!members.contains(&orphan), "{orphan} in {members:?}");
    }

    #[test]
    fn reads_the_computer() {
        let machine = LinuxReader::new().machine().expect("a reading");
        assert!(machine.logical_cpus >= 1);
        assert!(machine.memory_total > 0);
        assert!(machine.memory_available.unwrap_or(0) <= machine.memory_total);
        let cpu = machine.cpu.expect("the CPU times");
        assert!(cpu.busy + cpu.idle > 0);
    }
}
