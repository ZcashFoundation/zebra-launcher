# Resource monitoring

> **Status, 2026-11-16: phases 1 to 5 are built (the Resources card, live on Linux, macOS and
> Windows, with its history charts; the data volumes' free space and the disk and memory
> verdicts), and of phase 7 the parts the node registry of MULTI-NODE phase 2a makes possible
> (a sampler per node, since replaced by one [ResourceHub](#the-resourcehub) for every node,
> the node-scoped event and command, the herd's figures in the mock,
> the machine sampler fed the registry's data folders); phase 6 and the rest of phase 7 are
> the design.** Phase 3 was built on Linux, where the
> macOS and Windows code is only type-checked; its tests run on CI's macos-15 and windows-2025
> runners, and what neither could check is listed under [Phases](#phases), which says what
> each built phase changed from this design. [ARCHITECTURE.md](ARCHITECTURE.md) stays the description of what is built
> and is updated phase by phase as this lands. [MULTI-NODE.md](MULTI-NODE.md) is the plan it
> fits into.

Yes, for each node and for every process a node starts. Zeal already draws the boundary of
each node's process tree:

- **Windows:** each zebrad runs in its own job object. It joins the job while suspended,
  and its descendants cannot leave it (`process/windows.rs`, `attach_job`).
- **Unix:** zebrad leads its own process group (`process/unix.rs:16`,
  `cmd.process_group(0)`).

Nothing reads the OS's counters for that tree today. zebrad 8.0.0 exports `process_*`
metrics for its own process (not its children, and none on Windows), which the Grafana
overview's CPU, memory and file-descriptor panels show
([observability/README.md](observability/README.md)); 7.0.0 exported none.

This design measures each tree with small per-OS readers in `launcher-core`. One hub reads
every node's tree every 5 s, from the spawn until the supervisor finalizes the run, and a
second sampler reads the computer's totals. It adds no crate. The UI gains:

- a Resources card on each node's page;
- a resources table and sparklines on the overview;
- a one-line summary of the computer.

Disk and memory become causes in the health verdict: a disk that is nearly full or too
small for the chain, and nearly exhausted memory. CPU and I/O never raise a verdict.

[Alternatives considered](#alternatives-considered) compares this approach with building on
the sysinfo crate. In short:

- **Zeal's own readers and the job's accounting** report the figures the OS's own monitors
  show, and keep the CPU time of children that have already exited. sysinfo can do neither.
- **A quiet UI:** few verdicts, readable chart units, a mock flag per OS.
- **One sampler for every node**, the ResourceHub: one `/proc` scan per tick on Linux.

## Goals and non-goals

Goals:

- **Each node's whole process tree.** Show what it uses, from its spawn to its exit: CPU,
  memory, disk I/O, processes, threads and open files. Include the children a wrapper
  starts and the children that have already exited.
- **The computer beside it.** Show CPU, memory, swap or commit, and the free space on each
  data volume. That makes each node's share clear and shows what other programs use.
- **The OS's own figures.** Report what top and htop, Activity Monitor and Task Manager
  show, and say which figure it is where the OSes differ.
- **Causes, not alarms.** Turn the resource facts that stop nodes (disk and memory) into
  causes in the verdict and into explanations of crashes. Stay quiet while a node syncs.
- **Cheap.** A few system calls per process every 5 s, so measuring never slows a syncing
  node.
- **House rules.**
  - No mutexes.
  - A thin Tauri layer over testable crates.
  - No new crates.
  - `unsafe` only around OS calls.
  - Everything demoable in the mock and tested natively.

Non-goals:

- **Per-process network traffic.** No OS gives it to an unprivileged program:
  - Linux would need `sock_diag` on every live socket.
  - macOS has only the private NetworkStatistics framework (unconfirmed).
  - Windows' `SetPerTcpConnectionEStats` needs Administrators.

  zebrad's own `zcash_net_{in,out}_bytes_total` counters (P2P message bytes) stay the node
  card's Network row.
- **Other figures:** GPU, power, temperature and per-file I/O. Also PSS and USS:
  `smaps_rollup` is slow and takes the target's memory-map lock.
- **Limits and priorities:** no job limits, cgroups or nice. This design never changes how
  a node is started or stopped.
- **Zeal itself and its webviews in the UI.** The hub measures them as
  [Zeal's own row](#zeals-own-row), but nothing shows it yet: they count under "Other
  programs".
- **A history of each sample in the UI.** The card's tiles and process table read the
  samples the UI keeps in its memory (4 h); its charts and sparklines read the
  [history on disk](#history-on-disk) through `get_series`, one row every 10 s, so they
  reach across launcher restarts but not below 10 s.

## What is measured

Counters (CPU time, bytes read and written) are cumulative since the spawn and are read
against a monotonic clock. Rates come from their growth, so a missed sample loses no time.
Gauges (memory, counts, free space) are the value at the sample.

### CPU

| | |
| --- | --- |
| Meaning | User plus system CPU time of every process in the tree since the spawn, including processes that have exited. Its growth over wall time gives the rate. |
| Unit | Seconds (`f64`). The rate is in cores: 1.0 is one logical CPU fully busy. The UI also shows the rate as a share of the computer (cores ÷ logical CPUs). |
| Linux | From `/proc/<pid>/stat` for each member: `utime` + `stime` (fields 14–15) and `cutime` + `cstime` (fields 16–17, the children it waited for). Ticks ÷ `sysconf(CLK_TCK)` (USER_HZ, 100 on the usual kernels). |
| macOS | From `proc_pid_rusage(RUSAGE_INFO_V4)` for each member: `ri_user_time` + `ri_system_time` and `ri_child_user_time` + `ri_child_system_time`. Mach ticks × `mach_timebase_info` (125/3 on Apple silicon, 1/1 on Intel). |
| Windows | The job's `TotalUserTime` + `TotalKernelTime` from `QueryInformationJobObject(JobObjectBasicAndIoAccountingInformation)`, in 100 ns units. They include "all terminated processes no longer associated with the job". For each row of the process table: `GetProcessTimes`. |
| Cost | Linux: one 300-byte read per member, plus the tree scan. macOS: one call per member. Windows: one job query, plus one call per member. |
| Caveats | Linux has 10 ms resolution. On Unix, a member that is orphaned and then reaped outside the tree loses at most its last 5 s. On Linux, a child reaped automatically (its parent ignores `SIGCHLD`) is never folded into its parent and loses at most its last 5 s. On macOS XNU still adds it to the parent's `ri_child_*`, twice in the current source, so there it can be over-counted. No tree this design names ignores `SIGCHLD`: zebrad reaps with tokio, and Zebend's supervisor with `Popen.poll`. Under Rosetta (the x86-64 build on Apple silicon) the timebase is unconfirmed, so CPU reads "not available" there. A run's first rate is the average since the spawn. |

### Memory

| | |
| --- | --- |
| Meaning | Memory of the tree's live processes, summed, as the OS's own monitor shows it, and the highest it reached this run. |
| Unit | Bytes, shown in binary units (GiB, MiB) as the OS tools count. |
| Linux | `VmRSS` and `VmHWM` (the peak) from `/proc/<pid>/status`, in kB. This is htop's RES. |
| macOS | `ri_phys_footprint` and `ri_lifetime_max_phys_footprint` from the same `proc_pid_rusage` call. This is Activity Monitor's Memory column. |
| Windows | `WorkingSetSize` and `PeakWorkingSetSize` from `K32GetProcessMemoryInfo(PROCESS_MEMORY_COUNTERS_EX)`, plus `PrivateUsage` (commit charge) shown as "committed". |
| Cost | Linux: one read per member. macOS: no extra call. Windows: one call per member. |
| Caveats | A sum counts each shared page once per process. The tree's peak is exact for one process and a lower bound for several. proc_pid_statm(5) says the RSS values are "inaccurate because of a kernel-internal scalability optimization" (proc_pid_status(5) refers there for VmRSS and VmHWM); at zebrad's size that is negligible. Task Manager's default column, the private working set, reads a little lower than the working set. Its source, `PROCESS_MEMORY_COUNTERS_EX2`, needs Windows 10 or 11 22H2 with the September 2023 update and has no peak. zebrad's "State memory" (memtables plus block cache) is a lower bound for this figure and is shown beside it as a cross-check. |

### Disk I/O

| | |
| --- | --- |
| Meaning | Bytes the tree read from and wrote to storage since the spawn. On Linux, written is net of cancelled writes, subtracted process by process: bytes that never reached the disk because their file was deleted or truncated first come off the written count of the process that deleted or truncated it, down to 0 (see Caveats). |
| Unit | Bytes. Rates are shown in decimal MB/s, like the other disk figures. |
| Linux | `read_bytes`, and `write_bytes` less `cancelled_write_bytes` (never below 0), from `/proc/<pid>/io`; a kernel that prints no `cancelled_write_bytes` line counts as nothing cancelled. These count the storage layer. `rchar` and `wchar` are not used: they count every read and write call, sockets and pipes included. A process's counts include the children it waited for (`kernel/exit.c` adds a reaped child's counts to its parent). An exited root's `io` file is root's to read (a zombie has no memory map, so `/proc` gives its files to root), so its run's final reading takes the root's bytes from the rusage `waitid` reports for it before it is reaped: blocks of 512 bytes, written gross. The rusage also holds the gross writes of the members the root reaped after its last reading, whose cancels no reading of the root saw, so the figure is made net with the cancelled writes last seen of the root and of each member that is gone from the final reading and whose nearest ancestor left in it is the root. Only cancels in the last interval stay in. A member orphaned in that interval and reaped by init has its cancels taken off too, which can only make the figure low, and the published maximum hides a low figure. |
| macOS | `ri_diskio_bytesread` and `ri_diskio_byteswritten` from the same call. Reaped children are not rolled up: XNU's child rollup holds only times, wakeups and pageins. |
| Windows | The job's `IoInfo.ReadTransferCount` and `WriteTransferCount`. They cover every process ever in the job, but they count all I/O (files, network and devices), so Zeal labels them "I/O", not "Disk". For each process: `GetProcessIoCounters`. |
| Cost | Linux: one read per member. macOS and Windows: no extra call. |
| Caveats | Linux allows the read only for the same user's dumpable processes (`PTRACE_MODE_READ_FSCREDS`); otherwise the field is absent. A Linux kernel built without `CONFIG_TASK_IO_ACCOUNTING` has no `io` file: a member whose `stat` still reads with the same start time keeps its other fields, and the I/O is absent. Linux counts a write when the page is dirtied, and a dirty page that a delete or truncate drops before writeback as cancelled; a file written back before its delete still counts. The kernel charges a cancel to the process that deleted or truncated, which may not be the one that wrote, so one member's written figure can fall, or read 0 where its cancels pass its own writes. Cancels a process makes beyond its own writes are not subtracted, so those bytes still count in the tree's total. The tree's total never falls: it keeps the highest value it has published this run, even when a later reap folds the writer into the canceller and the sum drops. For example, a child writes 10 MB and its parent, which has written 1 MB, deletes that file before writeback: the parent reads 0 and the child 10 MB, so the tree shows 10 MB where 1 MB reached the disk, and still shows 10 MB after the parent reaps the child and reads 1 MB. On macOS an exiting member keeps the bytes last seen, so a child that lives less than one interval is missed. Windows figures cannot be compared with the other two. |

### Processes, threads and open files

| | |
| --- | --- |
| Meaning | The tree's live processes, their threads, and their open files (Unix) or handles (Windows). |
| Unit | Counts. |
| Linux | The members come from the tree scan. Threads: `stat` field 20. Open files: the number of entries in `/proc/<pid>/fd`, listed only for a `Reader::trees` request that asks for them (`TreeRequest::descriptors`; `tree` always lists them). A reading without them carries no count, and the tree keeps the count it last published. With them the reader reads the soft limit on the `Max open files` line of the root's `/proc/<pid>/limits`, at most 4 KiB (`NodeResources::fd_limit`): `None` for `unlimited`, a value over `u32`, a malformed line, or a root that is no member. A reading without the open files keeps the last limit too. |
| macOS | `proc_pidinfo(PROC_PIDTASKALLINFO)` gives `pti_threadnum`, and also the name, parent, process group and start time. Open files: the bytes `proc_pidinfo(PROC_PIDLISTFDS)` fills ÷ `size_of::<proc_fdinfo>()`. |
| Windows | The members come from the job's process list. Threads are not read, because that needs a machine-wide Toolhelp snapshot. Handles: `GetProcessHandleCount`. |
| Cost | Linux: one directory listing per member (zebrad holds a few hundred files), on the readings that ask for it. macOS and Windows: one call per member. |
| Caveats | Shown only, never used by a rule. zebrad manages its own file limit: when it opens its database it raises a soft limit below 16,384 to 16,384 where the hard limit allows (Zakura to 1,024 only), and gives RocksDB (limit − 48) / 2. That can come after the run's first reading, so the limit is read anew with every listing, not once per run. macOS and Windows read no limit. |

### The computer's CPU and memory

| | |
| --- | --- |
| Meaning | CPU busy across the computer over the last interval. Total memory, memory available without swapping, swap (Linux, macOS) or commit (Windows), and macOS's memory pressure. |
| Unit | Busy logical CPUs (cores) and the CPU count; bytes; a pressure level. |
| Linux | CPU: the first line of `/proc/stat` (busy = user + nice + system + irq + softirq + steal; idle = idle + iowait). CPU count: `sysconf(_NPROCESSORS_ONLN)`. Memory: MemTotal, MemAvailable, SwapTotal and SwapFree from `/proc/meminfo`. |
| macOS | CPU: `host_statistics(HOST_CPU_LOAD_INFO)`. CPU count: `sysconf(_SC_NPROCESSORS_ONLN)` through libc; nix 0.31.3 defines `SysconfVar::_NPROCESSORS_ONLN` only for Linux and Android. Memory: `hw.memsize` and `vm.swapusage`. Pressure: `kern.memorystatus_vm_pressure_level` (1 normal, 2 warning, 4 critical), which XNU lets any process read on macOS. Available memory is estimated from `host_statistics64(HOST_VM_INFO64)` as total − (internal − purgeable + wired + compressor) pages. |
| Windows | CPU: `GetSystemTimes` (busy = kernel − idle + user), only while `GetActiveProcessorGroupCount` is 1. CPU count: `GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)`. Memory: `K32GetPerformanceInfo` gives PhysicalTotal, PhysicalAvailable, CommitTotal and CommitLimit, in pages × PageSize. |
| Cost | One read, or two calls, per tick. |
| Caveats | `std::thread::available_parallelism` is not used: it follows cgroup quotas and CPU affinity, and on Windows it can undercount above 64 CPUs. On a computer with more than one processor group (above 64 logical CPUs), `GetSystemTimes` sums only the calling thread's group, so its busy share would describe one group's CPUs scaled to all of them; the computer's busy figure is then not read: the dashboard shows the CPU count without a busy share, and the diagnostics read "unknown". A node's share of the computer is still read, since its job's times cover every group, as the count does. `GlobalMemoryStatusEx` is not used for commit: its page-file fields are "the system or the current process, whichever is smaller". The macOS estimate is assumed to match Activity Monitor's "Memory Used" (unconfirmed), so verdicts there use the pressure level instead. |

### Free space on data volumes

| | |
| --- | --- |
| Meaning | Space available to this user on each volume that holds a node's chain state (its data folder, unless a link or a mount puts the state on another disk), the volume's size, and which nodes are on it. |
| Unit | Bytes, shown with `format::bytes` (decimal) as in the first run. |
| Linux | `statvfs` through nix, as `firstrun::free_space` does today: `f_bavail × f_frsize` and `f_blocks × f_frsize`. Volumes are grouped by `MetadataExt::dev()`. A volume's label is the folder's topmost ancestor on the same device. |
| macOS | The same as Linux. The label of the data volume can read `/Users`. |
| Windows | `GetDiskFreeSpaceExW` with its total out-parameter, which `firstrun.rs` passes as null today. Volumes are grouped and labelled by `GetVolumePathNameW` (for example `D:\`). Both are given the folder with its links resolved (`dunce::canonicalize`): `GetVolumePathNameW` does not follow a symbolic link or a junction that `GetDiskFreeSpaceExW` follows, so a `state` linked to another disk would get that disk's numbers under the data folder's name. A folder that cannot be resolved is read as written. |
| Cost | One call per volume every 60 s, on its own blocking task, because `statvfs` on a dead network mount can hang. |
| Caveats | Before the chain exists, the nearest existing folder above it is measured, but never a folder above the data folder: a data folder that cannot be read (its disk unplugged, its mount point gone, a network mount that dropped), or a link in it to such a disk, gives no reading rather than the space of the disk the folder above it is on. The first run still measures the nearest existing ancestor of a folder that does not exist yet. |

### Chain data size

| | |
| --- | --- |
| Meaning | How much space the node's chain data takes. |
| Unit | Bytes, decimal. |
| Linux, macOS, Windows | The Disk tile: zebrad's own gauge, `zebra_state_rocksdb_total_disk_size_bytes`; for a Zakura node its `zakura_state_rocksdb_total_disk_size_bytes` plus `zakura_state_static_files_total_disk_size_bytes`, the static files that hold its finalized transactions from 1.9.1. The [history](#history-on-disk)'s `d`, for every node, running or not: the space the files of its state folder take, `firstrun::dir_size` with `Measure::Allocated` (`st_blocks × 512` on Linux and macOS, so a sparse file counts only its written blocks; the files' length on Windows), up to `SIZE_WALK_LIMIT` (50,000) entries. A walk that reaches the limit gives a lower bound, which leaves `d` empty, and so does a state folder that cannot be read (no permission, a network mount that dropped); a missing one is 0. |
| Cost | The gauge: none (it is on the metrics page). `d`: a walk of each node's state folder every 10 minutes (`recorder::SIZE_TICKS`), the first when Zeal starts, each on its own thread; a node whose walk still runs skips the next. A Mainnet state holds about 16,000 SST files (estimate). |
| Caveats | zebrad refreshes its gauge every 30 s. It counts SST files only (no WAL, MANIFEST, logs or non-finalized-state backup), so it reads a little below the folder's size. `d` is up to 10 minutes old, and empty until the first walk ends. |

## Process trees

A node's tree is the process Zeal started and everything that process starts. The process
Zeal started is zebrad or a wrapper, such as Zebend's Python supervisor. How the members
are found depends on the OS.

### Windows: the job

`attach_job` (`process/windows.rs:165`) puts the suspended child in a new job before the
child runs. The job allows no breakaway, so every descendant is in it. This includes
processes in jobs that a wrapper creates under it ([nested jobs][nested-jobs]):

- The process list "consists of all processes associated with the job and its child jobs".
- The accounting "describes the usage of every process associated with that job, including
  processes in child jobs".

Each tick:

1. **List the members** with `QueryInformationJobObject(JobObjectBasicProcessIdList)`.
   While `NumberOfProcessIdsInList < NumberOfAssignedProcesses`, grow the buffer and retry,
   at most three times. Also grow it when the call fails with `ERROR_MORE_DATA`, which the
   documentation does not mention (unconfirmed).
2. **Check each pid.**
   1. Open it with `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)`.
   2. `IsProcessInJob(h, job)` rejects a pid now used by another process. A pid is not
      reused while a handle to its process is open ([Raymond Chen, 2011][chen-reuse]), so
      the answer holds while the reader keeps the handle.
   3. `WaitForSingleObject(h, 0) == WAIT_TIMEOUT` skips a member that has exited but is
      still listed while handles to it are open. ActiveProcesses is decremented only "when
      the terminated process exits and all references to the process are released".
      [`GetProcessTimes`][getprocesstimes] cannot make this check: its exit time "is
      undefined" while the process runs.
   4. Then read the creation time (the identity), memory, I/O and handle count. Read the
      image name with `QueryFullProcessImageNameW` through the same handle. That is one
      more call per member each tick, and the reader keeps nothing between ticks.
3. **Totals.** CPU and I/O come from `JobObjectBasicAndIoAccountingInformation`. They are
   exact and include processes that have exited. Memory is the sum over live members.

Parent pids are not used on Windows: Toolhelp's can be stale ([Raymond Chen,
2015][chen-ppid]), and the job's list is authoritative.

The job handle never leaves `process/windows.rs`. The probe carries a `Weak<Job>` that is
upgraded only for one read, so the sampler holds the job open at most to the end of a read
in flight; a `DuplicateHandle` copy would hold it for up to one tick. Closing the job is what
fires `KILL_ON_JOB_CLOSE`, so dropping the run's `ChildHandle` terminates a kill-on-close job
itself (`TerminateJobObject`): what is left in the job dies when the run is finalized, even
while a read holds the job.

### Linux: the group, parent links and sticky members

zebrad leads its own process group, but children can leave the group. zebrad's own zcashd
sidecar, when it is enabled, takes a group of its own, as does each run of its
`[notify] block_notify_command`. Zebend's services start with `start_new_session=True`. So
members are found in three ways.

1. **Scan.** Read `/proc` and each numeric entry's `stat`: the pid, ppid (field 4), pgrp
   (field 5) and starttime (field 22). Parse after the last `)`, because `comm` can contain
   spaces and parentheses.
2. **Select.** A process is a member when it is:
   - the root;
   - in the root's process group (its pgrp is the root's pid);
   - a child of a member that started no earlier than that member, which rejects a stale
     parent link to a reused pid;
   - a sticky member: a process seen as a member before and still alive with the same
     start time. It stays a member after it is orphaned and re-parented to init or to a
     subreaper such as `systemd --user`.
3. **Read** each member's `status`, `io` and `fd` directory.

The scan reads each `/proc` file as bytes, so a comm with any bytes (a name cut
mid-character at 15 bytes, a tab, a newline) never fails a read. A process its parent is
reaping reads state `X` with a group of -1: the scan leaves it out, and a member read in that
state is gone, as one whose pid is freed. A member's name comes from
`status`'s `Name:`, with invalid UTF-8 replaced by U+FFFD and control characters replaced,
so a name is always one line of plain text. macOS and Windows names get the same treatment.

The process group is safe from pid reuse: "A process group ID shall not be reused by the
system until the process group lifetime ends" ([POSIX.1-2024][posix-reuse], Base
Definitions §4.17).

The root's identity is checked once, at the run's first reading: btime +
starttime ÷ CLK_TCK must be within 5 s of the spawn time. A slow exec (a virus scan of a
new zebrad, a stalled disk) can date the root's start more than 5 s before the spawn and fail
the check; the root is then still found in its group, since the first reading finds it
unreaped. After that the root is known by (pid, starttime). Once the root or a member is
known, a process with the root's pid that is neither has a reused pid, so it and the group
members that started after it are left out.

**Boot time.** The kernel derives `/proc/stat`'s btime from the wall clock, so a clock step
moves it. The reader reads btime once, when it is made, and dates every member's
`started_at` from that value (if it cannot be read then, no tree is read), so a step
never moves a member's start. The UI's per-process rates match a process by pid and
start: a moved start would make a process look new for one sample, rated by its lifetime
total. The root check is the exception: the supervisor
dates the spawn on the wall clock as it reads at the spawn, so a run whose root is still
unknown is checked against btime as it reads at that scan. With the stored value, no run
started after a step would find its root.

**Cost.** The scan reads one `stat` per process on the computer. A Python scan of 146
processes took 0.84 ms. A Rust scan of a few hundred should take under 5 ms (unconfirmed;
phase 2 logs each tick's time). If hosts with thousands of processes prove slow, the
fallback is a full scan every 30 s and reads of known members in between. `Reader::trees`
reads several trees from one scan, so a tick's cost does not grow with the number of nodes:
the [ResourceHub](#the-resourcehub) calls `trees` once per tick for every node.

`/proc/<pid>/task/<tid>/children` is not used: proc_tid_children(5) says it is reliable
only when the children are frozen.

**What escapes.** A child that leaves the group and is orphaned before it is first seen
(within one 5 s interval) is never found. Today's `kill_group` misses it too. A cgroup
would close that hole, but it would depend on how each desktop delegates cgroups. That is
out of scope.

### macOS: the same rules through libproc

- **Members:**
  - `proc_listpgrppids(root)` lists the group.
  - A breadth-first walk of `proc_listchildpids` from each member finds children that left
    the group.
  - Sticky members are kept as on Linux.
- **List buffers.** Both calls return a count of pids, while the buffer size is given in
  bytes (`libproc.c`). Grow the buffer and repeat the call while the count fills it.
- **Per member:**
  - `proc_pidinfo(PROC_PIDTASKALLINFO)` gives the parent, group, name, threads and start
    time. The start time (`pbi_start_tvsec`, `pbi_start_tvusec`) is the identity.
  - On a zombie, `PROC_PIDTASKALLINFO` fails with ESRCH. The reader then calls
    `proc_pidinfo(PROC_PIDTBSDINFO)` with `arg` 1, which XNU answers for zombies:
    `pbi_status` is `SZOMB`, and `pbi_ppid` and the same start time give the parent and the
    identity.
  - `proc_pid_rusage(RUSAGE_INFO_V4)` gives the times, memory and I/O. It also works on a
    zombie.
- **The root** gets the same identity check as on Linux.

### Summing a tree across exits (Linux and macOS)

When a parent reaps a child, the kernel moves the child's whole CPU time into the parent's
rollup fields. On Linux it moves the child's I/O counts too. That moment is also when the
child stops being a live member. So the tree's total stays continuous if each live member
counts its own time plus its rollup:

```text
total(t) = Σ over live members (own + rollup) + lost(t)
```

- **A member whose parent is a live member disappears.** That parent reaped it, so its time
  is now in the parent's rollup. The scan is not atomic: the parent's `stat` may have been
  read just before the reap. So the departed member stays pending for one more tick. It
  moves to `lost` only if the parent's rollup still has not grown by its total. On Linux
  that happens when the child was reaped automatically because its parent ignores
  `SIGCHLD`; a child reaped that way is never folded into its parent.
- **A member with no live parent in the tree disappears.** This is the root, reaped by
  Zeal, or an orphan reaped by init. Its last-seen total moves to `lost`, and at most its
  last 5 s are missed. The root's are not on Linux: its run's final reading, taken after it
  exits and before Zeal reaps it, is its last-seen total ([The ResourceHub](#the-resourcehub),
  "Final reading").
- **macOS I/O.** macOS does not roll up I/O, so every departed member moves its last-seen
  bytes to `lost`.
- **Never decreasing.** The published total is `max(previous, total(t))`, so it never falls
  within a run. This hides the one-tick dip of a torn read.
- **Zombies** count as live until they are reaped. On Linux their `stat` keeps their final
  times. On macOS the list calls still return a zombie, but
  `proc_pidinfo(PROC_PIDTASKALLINFO)` fails on it with ESRCH. The reader then calls
  `proc_pidinfo(PROC_PIDTBSDINFO)` with `arg` 1, which XNU answers for zombies:
  `pbi_status` is `SZOMB`, and `pbi_ppid` and `pbi_start_tvsec`/`pbi_start_tvusec` give its
  parent and identity. Its final times come from `proc_pid_rusage`.

Example: a child uses 10 s before sample 1 and 1 s after it, and then its parent reaps it.
At sample 2 the child is gone and the parent's `cutime` has grown by 11 s, so the total
grows by 1 s, which is right. The rule in the first research note (sum each process's
growth, then add the growth of the rollups) gives 11 s.

Memory is the sum over live members. The peak is the largest of the previous peak, the sum
now and the largest member's own OS peak.

Windows needs none of this: the job keeps the totals.

### What the tree holds for each kind

| Kind | Tree |
| --- | --- |
| zebrad (bundled) | One process, unless `[notify] block_notify_command` is set, which Configure offers and `validate` allows. zebrad 8.0.0, as 7.0.0 before it, then runs the command through `/bin/sh -c` (`cmd /C` on Windows) at each best-tip change once it is near the tip, and reaps it (`zebrad/src/components/notify.rs`). On Unix each run has a process group of its own. A run alive at a sample is found by its parent link on Unix and by the job on Windows. A shorter run is never listed; its CPU still counts, through zebrad's rollup on Unix and in the job's totals on Windows. Zeal forces `[zcashd_compat]` off (`config.rs`), so zebrad starts no zcashd. |
| Zebend (MULTI-NODE phase 4) | `python3 -u node/ops/supervise.py run …` → one Python process per enabled service (`sync`, `rpc`, `mempool` and `follow` in Zebend's own `zebend.json`; `live` is disabled), each started as `{python} -u <script>.py` in a new session, so the OS names each after the interpreter. They are found by their parent link and then kept as sticky members. The services run helper programs: `follow` runs Bend binaries from `node/follow/bin` (among them `zebend-p2p`, and `nfb` through `tools/heavy.sh`) from a thread pool, and `rpc` runs `blockdelta`. The supervisor runs `ps`, `lsof`, `osascript` and, on macOS, `memory_pressure -Q`. A helper alive at a sample is listed by its parent link; the CPU of the others is counted through the rollup when they are reaped. |
| Zakura, Zaino, Zallet, zcashd build | Expected to be one process each (unconfirmed). The same rules apply. |
| Generic | Whatever the program starts. The same rules apply. |

## Backend

### Module layout (`crates/launcher-core`)

| File | What it holds |
| --- | --- |
| `resources.rs` | `MachineSampler` (one per app), the `Reader` and `MachineReader` traits, `TreeRequest`, `ExitIo`, `platform_reader`, `INTERVAL` (5 s), `VOLUME_INTERVAL` (60 s). |
| `resources/hub.rs` | The ResourceHub (one per registry): `spawn_hub` (with the history Recorder's sender, when it is set), `HubHandle::track` (a node's samples and `ended`), `FinalReadings` and `FinalReq`, `HubHandle::zeal`, `DESCRIPTORS_EVERY` (6). One actor and one `trees` call per tick for every tracked node and Zeal's own process, and a run's final reading on request; each run's close and every sample's memory to the Recorder; the pure filter of Zeal's reading (`without_nodes`). |
| `registry.rs` | `RegistryConfig.reader` (this platform's by default), `RegistryConfig.hub` and `RegistryConfig.recorder`; `spawn` starts a hub when none is given, with the Recorder's sender; `RegistryHandle::hub`. |
| `runtime.rs` | `spawn` gives a new `FinalReadings` to the supervisor it starts, then tracks the supervisor's probe on the hub with the node's spec watch and that channel's requests. |
| `resources/fold.rs` | Pure code: member selection, identities, the continuity fold, peaks, and an exited root's I/O (`Fold::exit_io`). Tested on literal process tables. |
| `resources/procfs.rs` | Pure parsers of `/proc` files, read as bytes (`stat`, `status`, `io`, `limits`, `/proc/stat`, `meminfo`). Compiled and tested on every OS. |
| `resources/linux.rs` | The Linux reader: `std::fs`, nix's `sysconf` and `getrusage`, no `unsafe`. One `/proc` scan per `tree` or `trees` call (`tree` is a `trees` of one); btime read once, when the reader is made; `fd` folders listed only for the requests that ask, with the root's soft limit of open files from its `limits`; Zeal's own tree, by its pid, without the spawn check, and its I/O from `getrusage(RUSAGE_SELF)`, without its reaped children's. |
| `resources/macos.rs` | The macOS reader: libproc, `sysctlbyname`, host statistics. |
| `resources/windows.rs` | The Windows reader: calls per process and for the machine. Job queries go through `process::windows::Job`. |
| `process.rs` | `TreeProbe` and `ChildHandle::probe`. On Windows, `ChildHandle.job` becomes `Arc<Job>`. |
| `process/windows.rs` | `Job::accounting`, `Job::process_ids` and `Job::contains`, next to `Job::terminate`. |
| `supervisor.rs`, `supervisor/actor.rs` | `SupervisorHandle::watch_probe`. `install_run` sets the probe and `finalize` clears it. On Linux, with `SupervisorConfig::final_readings`, the exit waiter holds an exited zebrad unreaped for the run's final reading (`waitid` with `WNOWAIT` through `libc::syscall`, since neither libc's wrapper nor nix returns the rusage), for at most `FINAL_READING_WAIT` (2 s). It tells the actor of the exit first (`ChildEvent::ExitSeen`), so a stop whose grace period ends during the hold is not escalated to a kill. |
| `firstrun.rs` | `volume(path) -> io::Result<Volume>`. `free_space` becomes `volume(path)?.available`. |
| `diagnostics.rs` | `resources_section(node, machine) -> String`, for Copy diagnostics. |
| `recorder.rs`, `recorder/series.rs`, `recorder/store.rs` | The [history on disk](#history-on-disk). `recorder.rs`: the Recorder thread (`channel`, `spawn`, `RecMsg`, `NodeFeed`, `Sources`, `Recorder::tick_at`, `Latest`, `RecorderHandle::flush`) the chain state sizes (`SIZE_TICKS`, `Recorder::wait_for_sizes`), the messages between ticks (`Recorder::receive_between_ticks`), forgetting a node's history (`forget`, `FORGET_WAIT`), the chart series (`Recorder::series`, `RecorderHandle::series`, `SERIES_WAIT`, `MAX_NAMES`), and the common range (`Recorder::compare`, `RecorderHandle::compare`). `series.rs`: each series' rows, rings and runs, the rows a span reads (`Series::rows`) and those of the finest tier at each time (`Series::finest_rows`). `store.rs`: `SeriesStore` (open with crash recovery, `append`, `flush`, `close`, `start_run`, `end_run`, `note_network`, `unwritten`), `prune`, `forget`, and the readers `read_rows`, `tier_files`, `newest_row` and `rows_back_to`. |
| `paths.rs` | `NodePaths::history_dir`, `node_json` and `runs_jsonl`; `Paths::zeal_history_dir` and `machine_history_dir`. |

Nothing moves: `ChildHandle`, `Job` and `firstrun` change in place. If the Windows reader
reuses the image-name code in `executable_of`, the extraction lands first, as a pure-move
commit of its own.

### The probe: from the supervisor to the hub

`Status` cannot carry a handle, so the supervisor publishes a second watch:

- `Actor` gets `probe: watch::Sender<Option<TreeProbe>>`, and
  `SupervisorHandle::watch_probe()` returns a receiver.
- `install_run` (`actor.rs:448`) reads `SystemTime::now()` and `Instant::now()` once. It
  uses them for `Status.started_at` (l.491) and `Run.started_at` (l.485), and sends
  `Some(handle.probe(id, wall, mono))`.
- `finalize` (`actor.rs`) sends `None` once it has published the run's exit in the status
  (`last_exit`, with `pid` and the addresses cleared): a reader of the probe and then the
  status, as the Recorder is, that finds the probe gone finds the exit too.

**What is measured.** A node is measured from its spawn to the end of its exit drain, and
on Linux through its exit (the hub's "Final reading"):

- Starting: the database open, and the start-up scan of an `indexer` build (zebra#11090).
- Running and Stopping.
- The exit drain, when lingering descendants show.

This differs on purpose from the RPC monitor and the metrics poller. They wait for
`Phase::Running` and for zebrad's log lines. Resources need neither, so every node kind
gets them.

**Windows.** The strong `Arc<Job>` lives only in `Run.handle`. `finalize` drops it right
after it clears the probe, before it answers the run's callers or spawns the next run. A read
in flight holds the job open to the end of that read, so dropping the handle terminates a
kill-on-close job itself.

### The ResourceHub

The ResourceHub (`resources/hub.rs`) samples the trees of every node it tracks from one
actor, with one `Reader::trees` call per tick, so on Linux one `/proc` scan serves every
node. It replaced a `ResourceSampler` per node, which read each tree with a `/proc` scan of
its own, on ticks that were not aligned.

**Wiring.** `registry::spawn` starts a hub with `RegistryConfig::reader` (`platform_reader()` unless a test injects one) every
`RegistryConfig::resource_interval` (5 s); `RegistryHandle::hub` returns it. For each node,
`Actor::new_runtime` makes the node's spec watch first. `runtime::spawn` makes a
`FinalReadings::channel()` before it starts the supervisor, sets
`SupervisorConfig::final_readings` to its sender, and once the supervisor exists calls
`hub.track(spec_rx, supervisor.watch_probe(), Some(final_requests))`.
`NodeHandle.resources` and `NodeHandle.ended` are the two receivers that returns. A
request sent before the track waits in the channel.

```rust
/// Starts the hub, which reads with `reader` every `every` (5 s), and Zeal's own process.
pub fn spawn_hub(
    reader: Arc<dyn Reader>,
    every: Duration,
    recorder: Option<RecorderSender>,
) -> HubHandle;

impl HubHandle {
    /// Sync: one command over an unbounded channel. Returns the samples, and the last
    /// sample of the newest run whose sample was withdrawn or replaced (`ended`).
    pub fn track(
        &self,
        spec: watch::Receiver<NodeSpec>,
        probe: watch::Receiver<Option<TreeProbe>>,
        finals: Option<mpsc::Receiver<FinalReq>>,
    ) -> (watch::Receiver<Option<NodeResources>>, watch::Receiver<Option<NodeResources>>);
    /// Zeal's own row (see below).
    pub fn zeal(&self) -> watch::Receiver<Option<NodeResources>>;
}

impl FinalReadings {
    /// A sender, for `SupervisorConfig::final_readings` (cheap to clone), and its requests.
    pub fn channel() -> (Self, mpsc::Receiver<FinalReq>);
    /// Sends `FinalReq { run, io, ack }` and waits at most `limit` for the ack.
    pub async fn read(&self, run: u64, io: Option<ExitIo>, limit: Duration) -> bool;
}
```

1. **Track.** `track` sends the node to the actor and returns the receivers of its samples
   and of `ended`.
   The channel is unbounded, so `track` needs no await: each node's runtime tracks its node
   once and the actor takes each track as it comes, so at most `MAX_NODES` + 1 wait (the
   nodes, and Zeal's own row, which `spawn_hub` tracks first).
2. **A new run is read at once.** When a node's probe names a new run, at its track or on a
   probe change, the hub starts a new `Fold` and reads that tree alone, with its open files.
   A probe that becomes `None` publishes `None`.
3. **The shared tick.** Every 5 s, starting one interval after the hub, the hub builds a
   `TreeRequest` for each node whose run is read, runs one `spawn_blocking(reader.trees(..))`,
   folds each reading into its run's `Fold` and publishes it. The actor awaits each read
   before it takes anything else. A slow reader delays the next tick
   (`MissedTickBehavior::Delay`) instead of piling reads up, and a track or a probe change
   waits for the read in flight.
   A tick leaves out a run whose last reading was read (counted from the read's start)
   less than half an interval before it: a new run read at once just before the tick, or
   while the tick was due, joins the following tick. Read on that tick, its second reading
   would come a few milliseconds after its first, and the fold's rate and the UI's
   per-interval rates would divide a clock tick or two of CPU (Linux counts in 10 ms
   steps), or a burst of I/O, by those milliseconds: 0 or several cores, and a spike that
   would set the CPU and Written charts' scale for 4 h.
4. **Open files.** Every 6th tick (`DESCRIPTORS_EVERY`, every 30 s) and the first read of
   each run ask for the open files. The Linux reader lists the `fd` folders only then, and
   reads the root's soft limit of open files with them; on the other ticks the fold keeps the
   last count and limit. A refusal is not hidden that way: it shows. macOS and Windows count
   the open files on every read.
5. **A probe change during a read.** A reading whose node's probe names another run, or
   none, when the read ends belongs to a run that is over, and is dropped. The actor then
   follows the change.
6. **Failures.**
   - A reader error logs one warning per run, then debug lines, and the node is read again
     on the next tick.
   - A reader panic is a bug, which the panic hook logs. It stops that node's reads, and
     withdraws its sample, until its next run. A panic in a call for several nodes does not
     say whose tree it was on, so each of those nodes is then read alone: only a node whose
     own read panics stops, and the other readings are folded as usual.
7. **Final reading (Linux).** The last seconds of a run, after its last tick, used to go
   unread (bugs-deferred row 8): a run that burned CPU or wrote a file in its last 5 s, or
   lived less than 5 s, showed none of it. Now the supervisor's exit waiter waits for the
   exit in `waitid(P_PID, pid, WEXITED | WNOWAIT)` on a thread of its own (not
   `spawn_blocking`, so a runtime dropped while zebrad runs never waits for zebrad), which
   leaves zebrad a zombie and reports its rusage. It sends `FinalReq { run, io, ack }` to the
   hub over the node's `FinalReadings` and waits at most 2 s for the ack, then
   `child.wait()` reaps.
   - On a request the hub reads that node's tree at once, alone and without the open files.
     The zombie root keeps its `stat`, so its final CPU times are read as usual, and its
     memory reads 0. Its `io` is root's to read by then, so the hub gives the root the bytes
     of `io` (`ExitIo`: the rusage's blocks × 512, written made net with the cancelled
     writes last seen of the root and of the members it reaped after its last reading,
     whose gross writes the rusage holds: see [Disk I/O](#disk-io)) before the fold. Members still alive come with the reading, and the
     fold settles departures as on a tick. The hub publishes the reading, then acks.
   - A final reading less than half an interval after the run's last reading keeps that
     reading's rate, as a tick would not read it so soon. The UI's sparklines and charts
     take their rates from the stored history's rows, 10 s apart, so a final reading
     milliseconds after a tick's adds to the next row's interval instead of making one of
     its own.
   - The hub closes each run at most once: a second request for it, or a request for a run
     the probe no longer names, is acked without a read. A run that ends before the hub
     followed its probe gets one read, its final one. The closed run is still read on the
     ticks until its probe changes, for descendants that outlive the root.
   - Without an ack within 2 s, when the read fails, or without a `FinalReadings`, the run
     ends with its last published counters, as before. So do runs on macOS and Windows,
     which still miss up to their last 5 s.
   - **The run's last sample.** The supervisor finalizes the run milliseconds after the ack,
     and the hub then publishes `None`, so the final reading and the `None` fall within one
     interval of the bridge's tick, which reads only the newest value: it would carry only
     the `None`. So whenever the hub withdraws a node's sample (the run ended, or its reader
     panicked) or replaces it with a newer run's, it first publishes that
     sample on the node's `ended` watch (`HubHandle::track`, `NodeHandle.ended`). The tick
     carries it as `NodeTick::ended`, read after `resources`, and the UI files it in the
     node's history before the tick's `resources` (`ResourceHistory::push_ended`, which
     skips the sample it took last, since a tick with every value carries it again). A run
     shorter than one tick, whose every sample falls between two ticks, is filed by its last
     sample too. If two runs end within one tick, only the second's last sample arrives.
8. **Drop.** A node is dropped when its probe's sender (its supervisor) closes, or when
   every receiver of its samples is gone. The hub ends when no handle and no node are left.
9. **Logs.** What the hub logs about a node goes in the node's span
   (`log_span::node_span(id)`, `info_span!("node", node = %id)` with no parent), built when
   it logs from the node's spec watch as it is then. A node that the first run's network
   switch renames (bugs-deferred row 21) logs under its new id; the registry's
   `a_renamed_first_nodes_warnings_name_its_new_id` checks it. The node's other
   actors follow its spec the same way (docs/ARCHITECTURE.md, "Launcher lines"). Zeal's own lines go
   in no span, so they reach the launcher's log. The hub logs in no span of its caller.
10. **The history Recorder.** With the Recorder's sender (`spawn_hub`, which
    `registry::spawn` calls with `RegistryConfig::recorder`), the hub tells the
    [Recorder](#the-recorder-thread) of each node's runs:
    - `RecMsg::RunClosed { node, run, spawned_at, totals, exact }`, once per run, with the
      run's last published sample as `totals`. `exact: true` once its final reading is
      published, before the ack; `exact: false` when the run ends without one: its probe
      changes or closes first, the final read fails, the platform takes none, or the node is
      dropped. It is sent before any reading of the node's next run is
      published, so the Recorder, which reads its channel after the samples, finds the close
      of a run before any sample of the next one. Zeal's own row has no runs to close.
    - `RecMsg::Memory`, after each read that publishes samples (a tick, a new run's first
      read, a final reading): the memory of each, so the Recorder's `mx` is the highest of
      every 5 s sample, not only of those it borrows every 10 s.

**One task for all nodes.** The actor waits on each node's probe, and on the receivers of
its samples, without a task per node. Each node keeps one boxed future that owns clones of
its probe receiver and its sender; the actor arms it when it polls it, and it is spent when
it wakes.

**Why 5 s:**

- It is the RPC monitor's cadence, so the card moves with the statistics beside it.
- A 10 ms CPU tick is 0.2 % of an interval.
- The cost stays negligible.

### Zeal's own row

The hub also measures Zeal itself, so Zeal's cost can be set beside the nodes'.
`HubHandle::zeal()` returns its `watch<Option<NodeResources>>`. The bridge's tick carries it,
and the [Recorder](#the-recorder-thread) stores it as the `zeal` series.

- **Probe.** `spawn_hub` tracks Zeal before any node, as run 0 of `std::process::id()`,
  dated at the hub's start. Zeal is read at once, then on every tick in the same `trees`
  call as the nodes. No run spawned it, so its root is taken as it is: the Linux and macOS
  readers skip the spawn check for a probe that names their own pid, which no node has.
  The group passed to `fold::select` is Zeal's pid; the nodes lead groups of
  their own, so none is selected by group.
- **Without the nodes.** Before the fold, on every platform, the hub drops from Zeal's
  reading each node's process, and that process's descendants. It knows a node's process by
  the pid of its run, or of the run its probe names now. The reading is in tree order, so a
  parent comes before its children. Then the hub sets the rollup of Zeal's own process to
  0: Zeal reaps every node, and the kernel then adds the node's whole CPU time to Zeal's
  `cutime` and `cstime` (`ri_child_*` on macOS). A descendant that is no node's, such as a
  WebKitGTK helper, counts while it lives. When it exits, its departure finds no growth in
  that rollup and settles as lost, as last seen, so only its last interval is missed.
- **I/O on Linux.** The kernel also adds a reaped child's I/O to its parent's
  `/proc/<pid>/io`. For Zeal's own process the reader takes `getrusage(RUSAGE_SELF)`
  instead, which counts the process's threads, the exited ones too, and no child:
  - read = `ru_inblock` × 512;
  - written = `ru_oublock` × 512.

  The kernel takes these blocks from the same counters as `read_bytes` and `write_bytes`.
  Both are gross: unlike a node's, Zeal's written is not net of cancelled writes, which are
  about 0 for its append-only logs. `getrusage` needs no `/proc` file, so the row keeps its
  I/O once [Network crawling](MAP.md#memory-only) has made Zeal's process not dumpable,
  which gives its `/proc/self/io` to root. When the call fails, or the kernel has no I/O
  accounting (no `io` file), the reading carries no I/O for Zeal's process, and the fold
  keeps its last figures. macOS does not add a reaped child's I/O to its parent, so there
  is nothing to take out.
- **First sample.** It has no `cpu_cores`: Zeal's CPU before the hub started is not one
  interval. `cpu_secs` counts from Zeal's start, and `run_secs` from the hub's.
- **P2P bytes.** The Recorder files Zeal's own P2P bytes in and out, which only
  [Network crawling](MAP.md#network-crawling) sends, as the stored row's `ni` and `no`: lifetime
  counters, like a node's, of this session's `P2pCounters` (atomics counted from Zeal's start,
  made at startup outside the crawler, so turning crawling off and on keeps them) on top of the
  earlier sessions'. Counts only. A history in which Zeal never crawled holds neither key, and
  Zeal's row holds nothing else new.
- **Coverage.**

  | OS | Zeal's row counts |
  | --- | --- |
  | Linux | Zeal and its descendants that belong to no node: its WebKitGTK processes |
  | macOS | Zeal's main process only. WebKit's XPC services are launchd's children, so they are not counted |
  | Windows | Nothing: "not measured". The reader reads a node's job, and Zeal is in none. The probe is compiled out, and `zeal()` holds `None` |

- **Failures.** The same rules as a node's, except that a reader panic withdraws the row
  for good, since Zeal has no next run.
- **Lifetime.** The row is tracked while any receiver of it lives, and each `HubHandle`
  holds one.
- **Tests.**
  - `zeals_row_drops_node_subtrees_and_their_rollup` runs the filter on a crafted reading.
  - `zeals_row_is_read_with_the_nodes_and_its_first_sample_has_no_rate` checks the hub.
  - `a_reaped_child_does_not_count_in_zeals_row` runs on Linux, in `tests/zeal_row.rs`. It is
    the only test in its binary that starts a process, so other tests' fakes are not this
    process's children. A
    fake-zebrad that spins 1.5 s of CPU time and writes 64 MiB is tracked as a node and reaped by the
    test. Over its life, Zeal's row must gain less than 1 CPU-second and less than 16 MiB
    written. Beside it, `zeals_row_records_its_p2p_bytes_and_nothing_else_new` starts no process:
    Zeal's row gets `ni` and `no` from the P2P counters, and no other key.
  - The footprint test (`tests/footprint.rs`, [DEVELOPMENT.md](DEVELOPMENT.md#footprint))
    reads `getrusage(RUSAGE_SELF)` right after each publication of the row it waits for,
    and checks the row's CPU-seconds and bytes written over its window, minutes long with
    four fake nodes, against `ru_utime + ru_stime` and `ru_oublock × 512`: within 10 %. Not
    its memory: on Linux `ru_maxrss` keeps the peak of the image a process replaced at
    `exec` (cargo's, for a test), so it is no measure of Zeal's.

### The machine sampler

```rust
pub struct DataDir {
    pub node: NodeId,
    pub path: PathBuf,
}

impl MachineSampler {
    /// The computer's CPU and memory every INTERVAL, and the volumes holding `data_dirs`
    /// every VOLUME_INTERVAL. Must be called inside a Tokio runtime.
    pub fn spawn(data_dirs: watch::Receiver<Vec<DataDir>>) -> watch::Receiver<Option<MachineResources>>;
    pub fn spawn_with(
        data_dirs: watch::Receiver<Vec<DataDir>>,
        interval: Duration,
        volume_interval: Duration,
        reader: Arc<dyn MachineReader>,
    ) -> watch::Receiver<Option<MachineResources>>;
}
```

- **One per app.** Each tick reads the CPU counters and memory in `spawn_blocking`. Busy
  cores are the growth of the counters over the interval.
- **Volumes.** Every 60 s, and when the folders change, each folder's volume is read on a
  blocking task of its own. The actor keeps at most one read in flight per folder, so a hung
  network mount delays only the folders on it: they keep their last reading, with its time,
  while the others' readings go on. A folder that leaves the list is forgotten; its stuck
  read can end on its own. Each read that ends regroups the newest readings by device, each
  volume listing the nodes it holds, and publishes them.
- **macOS host port.** The reader takes the host port with `mach_host_self` once and keeps
  it, because each call adds a send right.
- **End.** The task ends when every receiver is dropped.

### Publishing to the UI

| | One node (now) | Several nodes (MULTI-NODE phase 2) |
| --- | --- | --- |
| Event `node_resources` | `Option<NodeResources>` | `NodeResourcesEvent { node, resources }`; built as `NodeEvent { node, value }`, see phase 7 |
| Event `machine_resources` | `Option<MachineResources>` | unchanged |
| Snapshot command | `get_node_resources()` | `get_node_resources(node)` |
| Snapshot command | `get_machine_resources()` | unchanged |

- **Bridge.** The `node_resources` and `machine_resources` events above are gone: each
  node's resources and the computer's travel in the `tick` event every 5 s, when they
  changed, beside the nodes' other values (`bridge::forward_ticks`, see
  [ARCHITECTURE.md](ARCHITECTURE.md#ui-and-backend-ipc)), with the last sample of each
  node's newest run that ended (`NodeTick::ended`, see "The run's last sample" under
  [The ResourceHub](#the-resourcehub)). The snapshot commands are gone too: the full tick
  the UI asks for as it starts, and for each new node, brings every value. A zebrad sample is about 0.6 kB, a three-process tree about 1 kB.
- **App state.** `AppState` holds the `Zeal` handles, with the `machine` receiver; the bridge
  takes Zeal's row from the hub, and each node's receiver is in the registry, with its other
  handles.
- **Wiring in `start`** (`crates/launcher-core/src/zeal.rs`): the registry tracks every node on its hub
  ([The ResourceHub](#the-resourcehub)), and `start` starts the machine sampler on the
  registry's data folders:

  ```rust
  let machine = MachineSampler::spawn(registry.watch_data_dirs());
  ```

  `watch_data_dirs` follows the node list: each node's id and its chain's folder, so a node
  added, removed, renamed or given another folder needs no extra call.
- **Diagnostics.** `copy_diagnostics` appends `diagnostics::resources_section(..)`.

### Several nodes

- **Sampling.** The registry has one ResourceHub. Each node's runtime tracks the node on it,
  next to its supervisor, RPC monitor and metrics poller, with the node's spec watch and its
  supervisor's probe; the hub drops the node when the supervisor or every receiver of its
  samples is gone. The app has one `MachineSampler`, which takes the registry's data folders.
- **Summaries.** `NodeSummary`, planned in MULTI-NODE.md, gains `cpu_cores: Option<f64>`
  and `memory_bytes: Option<u64>` for the tray; the overview's card lines and table read
  the UI's histories.
- **Why one hub for all nodes.** A sampler per node came first: its lifecycle was the
  runtime's, so it needed no add-and-remove protocol, and a slow read of one node never
  delayed another. But on Linux it cost one `/proc` scan per node per tick, about a
  millisecond each on a busy host, and the nodes' ticks were not aligned. The hub reads every
  node from one scan on one tick. Its add-and-remove protocol is small: a track when the
  runtime starts, and a drop when the probe's sender or the samples' receivers are gone. A
  slow read now delays every node's next tick, never piling reads up; a failing read stays
  that node's.

### What the monitoring costs Zeal

`tests/footprint.rs` ([DEVELOPMENT.md](DEVELOPMENT.md#footprint)) measured it on
2026-12-09, with four fake zebrads on a 32-CPU WSL2 host running about 120 processes, beside
the same harness run before the hub and the Recorder existed. The rest of Zeal's footprint is
in [ARCHITECTURE.md](ARCHITECTURE.md#footprint).

| | Now | Before |
| --- | --- | --- |
| `/proc` reads | one scan per 5 s for every node and Zeal: 1.5 ms | a scan per node: four per 5 s, 2.9 ms |
| Zeal's row against `getrusage(RUSAGE_SELF)` over 605 s | 3.79 against 3.79 CPU-seconds; 13,107 KB written against 13,107 KB | no row |
| History files, six series (four nodes, Zeal, the computer) | 5.6 to 5.7 KB a minute in all; 136 to 137 B a row on average and 155 to 161 B in the largest series, so 1.4 MB a day per series and 1.6 MB for the largest, at 10,224 rows a day | none |
| Storage the history dirties (the Recorder thread's `write_bytes`, quiet nodes) | 16.4 KB a minute for the six series, about 3.9 MB a day each: an append dirties a 4 KiB page of each tier file again, so it is about three times the rows' bytes with appends every 5 minutes (about twelve times when they came every minute) | none |

Requests to each node: the monitor polls the tip every 10 s (every 2 s in the first 2
minutes of a start), `getinfo`, `getmempoolinfo` and `/ready` once a minute and the end of
support hourly, the metrics poller reads `/metrics` every 30 s, and PeerWatch asks
`getpeerinfo` once a minute ([PEERS.md](PEERS.md)): 12 a minute. The budget is ≤17 a minute
while a node syncs and ≤12 once it is synced, for every node, whether it is shown or not:
`get_node_peers`, the Dashboard's peer table, answers from PeerWatch's latest list and makes
no node request, and the Dashboard asks for it once a minute (every 15 s before PeerWatch).
On top of that, only while a book view shows one, on the desktop or on the website, PeerWatch
asks each node with `getnodeaddresses` at most once per 5 minutes (up to 0.2 a minute, and
never again in the run of a node without the method), one fetch at a time across the nodes,
and buffers its answer up to 4 MiB ([PEERS.md](PEERS.md#address-books)); `zeal-headless`
without a signed-in book view never asks it. The footprint test checks these budgets on fake nodes
([DEVELOPMENT.md](DEVELOPMENT.md#footprint)): ≤12 requests a minute to each, 0.2 more while a
book view is shown; `getpeerinfo` once a minute, which the Dashboard's asks do not add to;
`getnodeaddresses` at most once per 5 minutes of a shown book view, and once at most after
the view is hidden, a fetch that was due at the hide.

These are from the M3 review's runs (2026-12-09, 600 s each), after the rows lost their empty
fields and the appends went to every 5 minutes; the first runs measured 181 to 195 B a row,
larger than the 170 B the 1.8 MB a day estimate assumed. On a host with
2,600 processes one scan took 11 ms ([Open questions](#open-questions), phase 2), so the hub's
one scan per tick stays near that there, where a scan per node would cost it once per node.

The tick also carries each node's address-book gauges: the metrics poller reads zebrad's and
Zakura's `candidate_set_*` families and Zakura's `zakura_p2p_conn_active` into a typed
`MetricsSnapshot::peers` (`PeerGauges`) before it keeps `KEPT_FAMILIES`, so the families
themselves reach neither the tick nor the UI's history. That is about 30 B as JSON on each
metrics change, twice a minute, so about 60 B a minute per node (estimate, not measured). Its
TCP handshakes go the same way, into `turned_away` and `handshake`
([PEERS.md](PEERS.md#handshakes)): about 50 B more per read, while the handshake histogram's
buckets (26 samples in zebrad 7.2) never reach the tick, and the failures' family reaches it as
one sample, its total, not one per reason.

### What Network crawling costs

These are estimates from the map's design, with their arithmetic, not measurements: M4.6's
evidence run (3 h on Mainnet) replaces them. Network crawling is off by default, and only Mainnet
is crawled, while an own node runs there ([MAP.md](MAP.md#network-crawling)). Blocks come every
25 s.

| Cost | Crawling off | Crawling on | Arithmetic or bound |
| --- | --- | --- | --- |
| Node requests | none new | about 2.4 a minute in all, spread over the network's synced nodes | one `getblock <hash> 2` for each new block's origin, and a second one 20 s later for a block the node does not have yet; at most 6 at once, then one every 10 s: ≤ 11 in any minute, 6 a minute sustained ([MAP.md](MAP.md#block-origins)) |
| Connections | none | at most 4 probes at a time, and at most 8 listener connections | [MAP.md](MAP.md#network-crawling) |
| Crawler bandwidth | none | at most 3.3 MB a day with 100 reachable nodes, 4.5 MB with 400 | an hour holds N/6 reprobes of about 1 KB, 2 `getaddr` answers of about 30 KB, and at most 300 dials of about 0.2 KB to untried entries; the DNS lookups add a few KB a day |
| Listener bandwidth | none | about 0.9 to 1.3 MB a day per connection, 7 to 10 MB a day for 8 | pings, 0.39 MB a day; block `inv`s, 0.19 to 0.57 MB; transaction `inv`s, about 0.3 MB |
| Bandwidth bound | none | 100 MB a day in all | the daily budget, which pauses crawling until 00:00 UTC; 4 MiB per probe and 4 MiB an hour per listener connection |
| GeoIP download | none after the first | the same | 84.5 MB for each monthly update the user accepts |
| CPU of the `zeal-p2p` thread | none | at most 0.01 % of a core, read from the thread's own CPU clock | about 375 dials an hour at about 150 µs, 32 listener messages a minute at about 5 µs, and 400 GeoIP lookups an hour at about 10 µs: under 0.1 s an hour |
| Memory | about 0.1 MB once GeoIP is installed | about 1.5 MB more, 3 MB at most | the crawl table, 10,000 entries of about 64 B; socket buffers; 256 first sightings; 1,000 block origins |
| Disk | the GeoIP table, 41 MB | the same: nothing of the crawl is written | [MAP.md](MAP.md#memory-only) |
| Zeal's own row | — | the thread's CPU and memory, which are Zeal's process's, and its P2P bytes as `ni` and `no` | counts only |

### History on disk

`recorder/store.rs` keeps the history of each node, of Zeal and of the computer on disk, as
`launcher_types::history::Row`s. A row's counters are lifetime totals, so what was used over
any window is one row minus another. [The Recorder thread](#the-recorder-thread) takes a row
of every series every 10 s; the UI's histories stay in its memory until it reads the stored
rows.

| Series | Folder | `node.json` and `runs.jsonl` |
| --- | --- | --- |
| A node | `<node data>/history/` (`NodePaths::history_dir`) | beside the folder (`NodePaths::node_json`, `runs_jsonl`). Deleting the node's chain state, or removing the node with its data, deletes all of it (the Recorder forgets it first, below), and the rest of the node's `nodes/<id>` folder goes with a removal; the first node's data folder is the launcher's and stays |
| Zeal | `<data>/zeal/history/` (`Paths::zeal_history_dir`) | in the folder |
| The computer | `<data>/zeal/machine/` (`Paths::machine_history_dir`) | in the folder |

| Tier | File (UTC dates) | Rows | Kept |
| --- | --- | --- | --- |
| 10 s | `10s-YYYY-MM-DD.jsonl` | every row, about 135 to 160 B (measured), without `pc`, `ab`, `rd`, `ht` and `hs` | 2 days |
| 1 min | `1m-YYYY-MM.jsonl` | the last row of each minute, with `pc` and `ab`; `mx` is the most memory of the minute's rows, and `rd` is set when every row of the minute had it | 31 days |
| 10 min | `10m-YYYY.jsonl` | the last row of each 10 minutes, `mx` and `rd` likewise, with `ht` and `hs` too | 2 years |

- **Rows.** One JSON line each. A field with no value (Zeal's and the computer's rows have
  no height, peers or data size, the computer's no network, and Zeal's none before its first
  P2P byte) is left out rather than written as `null`, and
  reads back as none; `c` is written to the hundredth of a CPU-second.
- **Peer counts.** A node's row also carries `pc`, the peers PeerWatch saw join and leave
  it, `[joined in, joined out, left in, left out]`, a lifetime counter like `rq`, and `ab`,
  its address book by state from its metrics page (`MetricsSnapshot::peers`), `[live,
  stale, pending, new, failed]`. Every row in memory has both, so `Latest`'s rows do; the
  10 s lines leave them out (`SeriesStore::append`), and the minute and 10-minute rows keep
  them, since a coarse row is the newest of its minute or 10 minutes. Together they take
  about 50 to 60 B a row: about 79 KB a day of minute rows and 8 KB of 10-minute rows per
  node, some 5 to 6 % more than the 1.4 to 1.65 MB of its 10,224 rows a day (estimate, not
  measured).
- **Handshakes.** A node's row also carries `ht`, its failed TCP handshakes `[obsolete version,
  timeout, other]`, and `hs`, its successful ones' `[ms, count]`, from its metrics page
  ([PEERS.md](PEERS.md#handshakes)): lifetime counters like `pc`, each present once a page of a
  run gave it or the base counts any. Only the 10-minute rows store them, since the status
  document reads them a day apart (`Recent.now` and `Recent.day`), though every row in memory
  has them: about 40 B a row, so about 6 KB a day per node (estimate, not measured). After a
  crash of Zeal their base comes from the newest 10-minute row, so the 10 minutes still open are
  not counted, and no row falls below a stored one.
- **Ready.** A node's row in memory has `rd` when its run is live and the node is ready:
  `/ready` answers 200, or without a health port its tip is at its estimate, by statistics that
  answered within 45 s of the row (a hung node keeps its last ones). A coarse row keeps
  it only when every row of its minute or 10 minutes had it, so it means the node was ready at
  every 10 s row since its tier's row before; it is written only when set (about 15 KB a day
  per series), and rows stored without it read as not ready.
- **Writes.** `SeriesStore::append` only buffers. `flush` appends each file's rows in one
  write, opening and closing the file, so no handle stays open on a node's folder.
  `close` also writes the coarse rows of the minute and the 10 minutes still open, and
  syncs the files it appends to and those the last `flush` appended to. So the current file
  of each tier is synced even when the last flush took every 10 s row, and so is a file a
  tier left for a new one in that flush. Files appended to before had 5 minutes or more
  for the system to write them, and a sync of each at every exit would cost a flush of the
  disk's cache apiece. A file deleted since needs no sync. A file whose write fails loses
  its buffered rows, and the error goes to the caller.
- **Bounds.** A file goes once every row it can hold is older than its tier keeps
  (`prune`). A series keeps 167,040 rows (17,280 of 10 s, 44,640 of 1 min and 105,120 of
  10 min); at the measured 137 to 161 B a row that is about 23 to 27 MB per series, and 230 to
  270 MB for 8 nodes, Zeal and the computer. Since a file goes whole, a series holds up to a
  day, a month and a year of rows more just before its oldest files go: about 44 MB at 161 B a
  row, 440 MB for the 10 series. Over `CAP_BYTES` (1 GiB) for every series together, less
  what the perf records keep ([PERF.md](PERF.md#storage)), `prune`
  deletes the oldest files first, by the day their period starts and a coarser tier first on
  the same day, but never the newest file of a tier, which rows go to. Only file names of a
  tier's shape are touched. A series writes its 10,224 rows a day, about 1.4 to 1.65 MB
  ([What the monitoring costs Zeal](#what-the-monitoring-costs-zeal)).
- **`node.json`** is `{"v":1,"base":{…},"open_run":{"started_at":…,"h0":…}|null,
  "network":{"network":"testnet","since":…}}`: the lifetime counters before the open run
  (under the row's keys, `pc`, `ht` and `hs` included), the run while it is live, and a node's
  network with the time of its first row with a height after the network last changed (0 when no
  change was seen). Each tick whose row has a height notes the network the node's spec has
  (`NodeFeed::network`, `SeriesStore::note_network`): the first noted stands for the rows
  before too, and a change of network (Settings > Network, which keeps the node's folder)
  starts its chain's rows at that tick, since the heights before are another chain's
  (Chart series, below). A row with no height is of no chain, so a network saved and saved
  back before the node runs again changes nothing.
  It is replaced through a temporary file and a rename when a run starts, when it ends and
  when the network changes.
- **`runs.jsonl`** gets one line per run, before `node.json` drops it: started, ended, exit
  class and code, CPU-seconds, bytes read and written, heights at the start and the end,
  and `exact`. Runs leave it 2 years after their end. A node's line also says what the run
  ran, each key only when known: `sha256`, of the binary it executed (`Status.build`);
  `version`, the one it reported (`getinfo`'s `build`, left out when longer than 64 bytes,
  since the node's answer is not trusted to be short); and `verification`, how Zeal came by
  the binary: `bundled`, `picked`, or `release:<commit>` for a verified release (`release`
  when its signature names no commit, as Zakura's), from the program the run was spawned
  with (`Status.program`), not one saved since, and the commit in the `verified.json` its
  spawn checked it against (`Status.commit`). They are
  taken while the run is live, so a run Zeal did not see end has none.
- **A run's start and end** (`start_run`, `end_run`) change the store's base and open run
  first, whatever the writes of `node.json` and `runs.jsonl` do, so the rows (the base plus
  the open run) never fall and the line keeps the run's start and `h0`. A line that could
  not be appended is kept, and appended before the rows at the next `flush`; a `node.json`
  whose write failed is written again then. The error goes to the caller.
- **Torn lines.** Reading skips a line that does not parse, such as the torn last line of
  a crash. An append after a torn line starts a new line, so the next row is whole.
- **After a crash of Zeal.** `SeriesStore::open` takes each counter's base as the larger of
  `node.json`'s and the newest stored row's. That row already counts the run that was live,
  so no counter goes back. A run `node.json` still holds open is closed with a line built
  from that row and marked `exact: false`, unless its line was written before the crash.
  The crash loses the rows not flushed yet, at most 5 minutes of them, and the coarse rows
  still open.

#### The Recorder thread

`recorder.rs` runs one OS thread, `zeal-recorder`, that owns every series' files and
publishes `watch<Arc<Latest>>`. A slow disk delays only that thread. A folder that hangs (a
node's history on a network mount gone away) blocks it: every series stops, the Alerts task
takes a `Latest` unchanged for a minute (`recorder::STALLED_AFTER`) as a failing Recorder
(ZEAL ERROR `recorder` 5 minutes later), and its channel, which holds at most `recorder::QUEUE` (1,024)
messages, drops what comes past that (`recorder::offer`) rather than growing.

- **Wiring** (`start` in `crates/launcher-core/src/zeal.rs`, and the footprint test): `recorder::channel()`
  makes the bounded std `mpsc` channel first, and `RegistryConfig::recorder` takes its sender, so the
  registry's hub can hold it. After the registry, the machine sampler and PeerWatch,
  `recorder::spawn` starts the thread on the receiver with
  `Sources::of(&registry, machine, peers.samples, counters)`: the node list (a `NodeFeed` per
  node, made from its handle every tick), the hub's row of Zeal, the computer's samples,
  PeerWatch's, and the crawler's `P2pCounters`. `Zeal::recorder` keeps the `RecorderHandle`.
- **The loop.** The thread waits on `recv_timeout` until its next tick, every 10 s
  (`recorder::EVERY`), the first at once, and keeps the messages that come meanwhile.
- **Each tick:**
  1. It borrows every node's probe, status, statistics, details, samples (`resources` and
     `ended`), metrics and request counter, PeerWatch's samples, Zeal's row and P2P bytes,
     and the computer's.
  2. It takes the kept messages and those still in the channel: after the borrow, since a
     borrowed sample of a node's next run then always finds the hub's close of the run
     before it.
  3. It builds one `Row` per series. A node's counters are its base (the lifetime totals
     before its open run, in `node.json`) plus that run's own: CPU, read and written from the
     run's samples, up seconds on the wall clock from its spawn, the network bytes from its
     metrics page (`zcash_net_{in,out}_bytes_total`, taken only from a page read after the
     run's spawn), Zeal's requests from `NodeHandle.requests`, and `pc` from PeerWatch's
     sample of the run (its joins and departures, when the sample's registry serial and run
     are the node's; a PeerWatch that started again counts from 0, which reads as a fall),
     and `ht` and `hs` from its metrics page, as the network bytes, each the largest the run's
     pages gave. `ab` is the metrics page's address book. `up` is whether the probe
     names a run. `m`, `f` and `th` come from the live run's sample, and `mx` is the most
     memory of every sample the hub sent since the last row. Zeal's row counts from its
     base plus this session's, its `ni` and `no` from the P2P counters' bytes, and the
     computer's busy CPU-seconds add up the busy cores over the time between its samples (not
     across a gap of more than 3 ticks). The computer's row
     is up only while the sampler holds a sample, which it does not before its first (the
     first tick often comes sooner) or after its reader panicked: such a row measured
     nothing, not 0 B in use and 0 cores busy. Its first row of a session is not up either,
     as it counted no CPU-seconds yet: when Zeal starts again within 3 ticks of its exit (the
     updater's restart), the exit's row is in reach, and the rate to it would read 0 cores.
     A row whose sample has no CPU figure (a node's under Rosetta, the computer's on Windows
     with more than one processor group) is marked `cu`, and a node's row whose sample has no
     I/O counters (the OS refused them) `iu`. The counter stood still there, so the CPU rate,
     or the read and write rates, to and from that row are gaps, not 0: in a chart, and in
     the rates the status document, the digest and perf's busy cores take from `Recent`
     (`Recent::cpu_cores`, `Recent::io_rate`), which also take none to or from a row that is
     not up. Both marks are left out when false.
     A node's `d` is the newest size of its chain state (below).
  4. It keeps each row in the series' 6 h ring (2,160 rows) and a day of its 10-minute rows,
     both filled from the files when the series opens, and buffers it for the tiers. The
     buffers are appended every 30 ticks (5 minutes: the system writes a file a 4 KiB page at
     a time, and every append dirties again the page the last one left, which was written
     already, so appending every minute cost the disk about 12 times the rows' bytes), and
     the tier files past their retention or
     over the cap are pruned every 10 minutes.
  5. It publishes `Latest`: each series' row with its rows from 1 minute, 10 minutes and a
     day before (`Recent`), each node's ready window (`ready`, below), and `failing_since`,
     the start of the oldest streak of failed writes, for an alert. The rows from before are picked by their times, and only among
     those taken since the clock last stepped back: after a step back the older rows'
     times no longer tell their age, so each is empty until the rows since reach that far.
     A step forward looks like a gap (Zeal closed, the computer asleep), and a rate across
     it counts the jump. `Recent::chain_since` says when a node's chain starts (`node.json`'s
     `network`): a reader of its heights, as the status document's blocks a minute, takes no
     row from before its network last changed, whose heights are another chain's.
- **Ready window.** Every 60 ticks (`SIZE_TICKS`, 10 minutes), the first included, the thread
  reads each node's 1-minute rows of the last day, those not written yet included (about
  250 KB), but none from before its network last changed, and keeps `history::ready_window`
  over them: the sums, over each pair of rows at most
  2 minutes apart that both have `rd`, of the CPU-seconds, seconds, bytes written, blocks (the
  heights it rose), peers times seconds and network bytes, with the highest `mx`. A counter
  that fell adds nothing. A pair with a row marked `cu` makes the CPU-seconds unknown
  (`null`), and one with a row marked `iu` the bytes written. The status document's `day`
  and `efficiency.tip_24h` come from it
  ([ALERTS.md](ALERTS.md#status-document)), so a restart and its catch-up stay out of the
  figures at the tip.
- **Chain state sizes.** Every 60 ticks (`SIZE_TICKS`, 10 minutes), the first included, the
  thread starts a walk of each node's state folder, each on a thread of its own
  (`zeal-sizer`), and goes on ticking. A folder that hangs, on
  a network mount that dropped, so holds up only its node's size; a node whose walk still
  runs skips the next. A walk measures the space the files take
  ([chain data size](#chain-data-size)) and sends the size on a channel of its own, which
  the next tick reads: from then on every row of the node repeats it as `d`, until the next
  walk. A size is dropped when the node's history
  or state folder moved since the walk started. A walk that reaches
  `RecorderConfig::size_limit` (`SIZE_WALK_LIMIT`) entries leaves `d` empty, logged once
  until a walk fits again; a state folder that cannot be read (`firstrun::dir_size`'s
  error, anything but not found) leaves it empty too, logged once until a walk reads it, while
  a missing one, as after Delete node data, is 0. `Recorder::wait_for_sizes` lets a test that drives the ticks
  wait for a walk.
- **A node's runs.** A run opens with the first sample the hub publishes of it:
  `node.json` notes it, with the height the node last had. It closes when the hub's
  `RunClosed` came, the probe moved on and the status shows the run's exit (at once when a
  newer run's sample shows): its
  totals, which never fall below what its samples showed, join the base, and its line,
  with the exit class and code of the supervisor's status, goes to `runs.jsonl`. The status
  holds only the newest exit (`last_exit`), which is the exit of run `Status::run` while
  `started_at` is empty and of the run before it while a run lives; a refused start
  (`spawned: false`) is no run's exit. A run whose
  close came and whose exit does not show within 3 ticks closes without them: so does a
  run whose exit a later run's or a refused start's replaced before a tick saw it. From the
  `RunClosed` on, the run's counters stay as they are, so the row does not move when they
  join the base. A close of a run no sample of reached the Recorder counts that run at once;
  a duplicate, or a close of a run older than the one counted, is ignored. A run whose
  probe moved on and whose close has not come within 3 ticks (a hub with no sender) is
  closed with the last counters seen, `exact: false`. A node removed with its data kept and
  added again since the last tick runs under another runtime on the same folder, whose runs
  are numbered from 1 again: the old runtime's open run closes at once, with the totals of
  the hub's close of it when the channel holds it (the tick reads the channel before it
  follows the list, and handles what it took after its borrow), and a close of a run the
  old runtime spawned no later than that run is ignored, whenever it comes.
- **Zeal's series** has one run per session of Zeal, from the hub's row; the flush at exit
  closes it with `exact: true`, and after a crash the next start closes it with
  `exact: false`. **The computer's** has no runs.
- **Exit.** Once the nodes stopped, the exit flow calls `RecorderHandle::flush`, which sends
  `RecMsg::Flush` and waits at most 10 s (`FLUSH_WAIT`). The thread takes a last row of
  every series, closes the runs whose probe moved on and Zeal's, writes the coarse rows still
  open, appends every file and syncs those of the last minute (`close` above), answers and
  ends. `flush` is true once the Recorder has flushed (`Recorder::finish` sets a shared
  flag before it answers), so a second shutdown, which the end of the event loop runs
  beside the exit flow's, finds the flush done even though the thread ended and dropped
  its message. It is false only when the Recorder did not answer in time, or ended without
  a flush (its thread panicked): the exit flow then warns that history may be lost.
- **Before an update's install.** The Windows installer ends Zeal without the exit flow, so
  once the nodes stopped the update calls `RecorderHandle::checkpoint`, which sends
  `RecMsg::Checkpoint` and waits at most 10 s. The thread takes a last row of every series,
  closes the runs whose probe moved on, as at an exit (the hub's close of a run that ended
  without a final reading may come only after the installer ended Zeal), appends the
  buffered rows, syncs the files written and answers. Zeal's run stays open and the
  thread goes on ticking, in case the install fails.
- **Chart series.** `RecorderHandle::series(nodes, kind, span, since)`, for the app's
  `get_series` command (`src-tauri/src/commands.rs`), sends `RecMsg::Series` and waits at
  most 10 s (`SERIES_WAIT`) for the answer on a oneshot; the thread answers as the message
  comes, between ticks or within one, and skips a request whose asker stopped waiting. A name is a node's id, `zeal` or
  `machine`; a name with no series gets none. The handle asks for each name once and for the
  first 10 at most (`MAX_NAMES`: every node, Zeal's and the computer's), so a caller cannot
  have the thread build one series many times. Each series is
  `launcher_types::history::series_from_rows` over the rows its span reads
  (`Series::rows`): the 6 h ring for 1 and 6 hours; the 1-minute tier for 1 and 7 days and
  the 10-minute tier for 30 days and all, from the tier's files (`store::rows_back_to`)
  and then its rows not written yet, those buffered and the minute or 10 minutes still open
  (`SeriesStore::unwritten`), so a chart has the last tick's row. A span reaches back from
  the last tick, whose time the answer carries (`SeriesReply::at`): asked within a tick, the
  thread answers after the tick's borrow and before its rows, so `at` is the tick before,
  whose rows are the newest the answer reads. With `since`, only the points of rows taken
  after it; the rows read start 3 steps before the first point (`GAP_STEPS`), so its rate
  counts from the row before it. A chart passes the last answer's `at` as `since`, which
  loses no row, for the by-height kinds too, whose x is no time. A `since` later than `at`
  comes from before a backward step of the clock: it gets the whole span, and the answer's
  `since` is `None`, so the chart replaces its points instead of waiting, empty, until the
  clock passes it again. A node's height, blocks behind and the by-height kinds read only
  its rows taken since its network last changed (`node.json`'s `network`): Mainnet's and
  Testnet's heights in one line would give the Height tile and Blocks per minute a change
  of minus the old chain's height. A `since` from before that change gets the whole span in
  the same way, so a chart that drew the old chain's points replaces them. A span reads the rows counting back from the newest, through the
  rows not written yet and then each file from its end, until the first row taken before
  its start: rows before that one are older, or from before a backward step of the clock,
  which a chart does not show (below). `rows_back_to` reads a file in chunks from its end,
  8 KiB first and twice as many each time up to 1 MiB, so a refresh every 30 s reads a few
  KiB of the month's file of minute rows (up to about 7.6 MB) or of the year's file of
  10-minute rows, not all of it; it does not read a file of a period after the newest
  row's (rows from before a backward step) or before the span's start. A series carries the node's name for a legend, "Zeal" or "Whole computer", and at
  most 720 points. The Dashboard reads it (`ui/src/series.rs`): the node's CPU, memory,
  read and write rates, height, blocks behind and peers, and the computer's CPU and memory,
  at once and every 30 s while it is on screen, each time from where the last answers
  reached. A range reads a span: 15 min and 1 h the last hour, 4 h the last 6 hours, each
  cut back from the newest row, and All all of it. For a span read from a coarser tier it
  asks from the start of the step that held the last answer's `at`, as that step's row
  stood for it while it was open, and replaces its points from there.
- **Peer history.** `RecorderHandle::peer_history(nodes, range, since)`, for the app's
  `get_peer_history` command (the network's Running nodes, at most 8), sends
  `RecMsg::PeerHistory` and is answered as series are. It reads each node's rows
  (`Series::rows`) from the newest back: the minute tier for a range in seconds (15 min,
  1 h, 4 h), and the 10-minute tier without one (All). A first load reads back to 3 columns
  before the first it returns. A refresh with `since` reads back to one tier step before its
  first column, where the row that column's churn starts from is, and again to 3 columns
  before only when a gap left no row there; so on All, whose columns span days, it reads
  about one column of rows. All's span starts at the oldest row of any of the nodes, the
  first row of its oldest 10-minute file (`store::oldest_row`, which reads at most 8 KiB of
  it), so only a first load reads every row. `peer_columns`
  (`launcher-types/src/peers.rs`) groups them into at most 60 columns lined up on multiples
  of their width: a range's 60th rounded up to a minute (1, 1 and 4 minutes), or the stored
  span's 60th rounded up to 10 minutes. A column has the newest `ab` of its rows and, as
  `churn`, how far `pc` grew since the column before with rows: none when that one starts
  more than 3 columns earlier (`GAP_STEPS`), or when a counter fell. With `since`, the column holding it
  and those after come back, and the answer's `since` follows `SeriesReply::follows`. The
  answer carries the columns' `width`: All's grows with the stored span and moves when
  pruning does, so a chart whose width or nodes differ from those it holds asks again without
  `since`.
- **Common range.** `RecorderHandle::compare(nodes)`, for the app's `compare_nodes` command,
  sends `RecMsg::Compare` with the first 10 names, each once, and is answered as series are
  (`history::CompareReply`). It compares the nodes over the block range they all synced on
  their chain now: from the highest of their first heights to the lowest of their heights
  now and of the heights at which each first turned ready (its first row with `rd`), each
  read from the node's rows since its network last changed that have a height, from its last
  fall of more than 1,000 blocks between two rows on (`MAX_FALL`: its state deleted, or a new
  state version, so it synced again; a window over both passes would count more blocks of
  work than its heights span). So every
  window ends inside each node's sync: one that ran on to a synced node's height now would
  hold all its time at the tip, which grows with time rather than with blocks. Each node's
  figures run between its first rows at or above the two ends (`history::NodeRange`):
  CPU-seconds, bytes written and received (each `null` when a row did not measure it), wall
  and running seconds, each `null` when it did not rise, and the load the node ran beside,
  as a sync's ([ALERTS.md](ALERTS.md#status-document), `sync`): `sibling_cores`, the cores
  Zeal and the other nodes (of any network) used, and `elsewhere_cores`, the rest of the
  computer's busy cores, both over the seconds the computer recorded between its first rows
  at or after the node's two, from every series' CPU-seconds as they stood at those rows
  (`alerts::status::load`), and both `null` when the node's own CPU-seconds are. The
  computer's whole busy cores would hold the node's own CPU, and its siblings'. Each row
  comes from the finest tier that holds its time (`Series::finest_rows`: the 10-minute rows
  before the first minute row, the minute rows before the ring's first, then the ring, each
  ring row ready when its minute's row is, as the 10 s files keep no `rd`), with nothing
  interpolated, so the heights of a node's two rows come with its figures. Over fewer than
  10,000 blocks (`MIN_COMPARED_BLOCKS`) the answer gives the range and no figures. A node
  whose own two rows are fewer than 10,000 blocks apart gets their heights and no figures:
  it passed the range's ends, or most of it, within one stored row (a sync faster than 17
  blocks a second in the 10-minute tier, or 167 in the minute tier), where its figures would
  be 0 or a cost over far fewer blocks. A name of no node is left out, and so is a node on
  another network than the first node named: its heights are other blocks. It reads every stored
  row of each node's chain, a node at a time, and keeps a node's rows only up to its first
  ready one, as no window ends past it: a node synced months ago keeps its sync, not its
  months at the tip. Then it reads every series from the earliest window's start, a series
  at a time, and keeps only its CPU-seconds at the windows' ends. So it is asked only on
  demand, never on a timer, and the same names asked again within a minute of ticks
  (`COMPARED_FOR`) are answered as they were (the newest 4 answers kept, all dropped when a
  node's history is forgotten), so viewers asking again and again do not keep the thread
  from its ticks.
- **After the clock stepped back** (NTP, or a dual-boot computer whose clock keeps local
  time), the rows are still read in the order they were taken, but `series_from_rows`
  gives a point only to a row taken at or before the time of every row after it. The rows
  from before the step whose times the new rows reach again give none, so no point sits
  after the newest row or between the new ones; the rows older than the step keep theirs,
  and the first row after the step starts with a gap, so no rate spans it. A step of less
  than a tick (10 s) moves no row behind another.
- **Failures.** A series whose files cannot be opened records nothing and is tried again
  every tick. A failed write (open, append, `node.json`, `runs.jsonl`) is logged once per
  streak for each series (`logfile::FailureStreak`). A run closes once even when its line or
  `node.json` cannot be written: its totals join the base at once, and the store writes
  both at its next flush.
- **Nodes that leave the list** are dropped without a write, since a removal may be
  deleting their folders: their rows not flushed yet are lost, and a run left open is
  closed when their history is opened again.
- **Forgetting a node's history.** `RegistryHandle::delete_data` (Delete node data) and a
  removal with the node's data, once the chain state is gone, send `RecMsg::Forget` with the
  node's files through the registry's sender (`recorder::forget`)
  and wait at most 10 s (`FORGET_WAIT`) for the answer. The thread handles it as it comes,
  between ticks or within one: the node's series starts again from nothing, with no write
  (its rings, base, failures and size go; the run open then, its late `RunClosed` and the
  requests Zeal sent so far are not counted again), its rows leave `Latest` at once (the
  Alerts task would take their counters as the start of the node's next run), a tick that borrowed the node before
  the forget takes no row of it, and `store::forget` deletes `node.json`, `runs.jsonl` and
  the history folder. A node still listed opens new files at the next tick and counts from
  0; between ticks, a node removed has left the list already, which the next tick follows.
  `Recorder::receive_between_ticks` lets a test that drives the ticks take the messages as
  the thread does between them. Without a Recorder, or when it does not answer or cannot delete them, the registry
  deletes the files itself, retrying for a moment. A history that cannot be deleted fails
  Delete node data (after the state went) and names its path in a removal's error. For a
  node with a folder of its own, the folder's removal takes what the forget left. A
  deletion cut short once the state was moved aside to `state.deleting` (a file there that
  cannot be removed) still forgets the history, since the chain is gone, and then fails. A
  deletion refused because the node's data folder is missing (its disk unplugged) forgets
  nothing: the chain is still on that disk.
- **Tests** (`crates/launcher-core/tests/recorder.rs`): rows follow fake watches on a short
  tick, and a second flush finds the first done, while a Recorder whose thread ended
  without one reports no flush; counters never fall across runs, closes and their races; the hub closes each run
  once and before the next run's readings, also when the probe names the next run with no
  final reading of the last, and when the final reading of a run comes before the hub
  followed its probe; a close the hub sends between a tick's start and its borrow reaches
  that tick, so the run closes exactly; the checkpoint before an install closes a stopped
  run whose close has not come with its exit, so Zeal ended there loses no class or code
  of it; `mx` is the highest of the hub's samples; the
  chain state is sized every `SIZE_TICKS` ticks by the space it takes, and a partial size is
  not recorded, nor is an unreadable state folder's (a missing one is 0); a node forgotten within a tick gets no row and its files do not come back,
  then it counts from 0, while one forgotten between ticks leaves `Latest` at once and gets its row, from 0, at the next; `Latest`'s rows from a minute, 10 minutes and a day before after a
  restart, and none from before a backward step of the clock; one warning per streak of failed writes; each span reads its
  ring or tier with the rows not written yet and reaches back its length from the last
  tick; `since` gives only the points of newer rows, the first a rate from the row before
  them; a series has at most 720 points, each still the run's rate; after a network change
  a node's height, blocks behind and CPU by height have only the new network's rows, also
  for a `since` from before the change and after a restart, while its CPU keeps the rows
  before, and a network saved and saved back before a run keeps them all; `zeal` and `machine`
  read their folders, through the thread's oneshot, as peer history comes; `pc` counts on from `node.json`'s base
  across a run's close and a restart, only from samples of the node's serial and run, and
  rides `Latest` and the coarse rows but no 10 s line; peer history reads each range's tier
  in its column width, and from `since`, All's too; and a crash: the test binary runs
  itself as a child that records a running node, is killed with `SIGKILL` after two ticks,
  and a Recorder started on the same folder lowers no counter and writes one `exact: false`
  line to `runs.jsonl`. `tests/registry.rs` (`deleting_a_nodes_data_forgets_its_history`):
  Delete node data has a running Recorder forget the node's earlier history, which counts
  from 0 again, and removing the first node with its data leaves none of it behind;
  (`a_chain_state_deletion_cut_short_still_forgets_the_history`) both do so too when a
  locked folder in the moved-aside state makes them fail.

## Types

### launcher-types: `src/resources.rs`

The module is re-exported from `lib.rs` like `nodes.rs`. It holds plain serde types that
build to wasm. Optional fields carry `#[serde(default)]`, as in `NodeDetails`. Function
bodies are left out in this section.

```rust
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::NodeId;

/// The most processes one sample lists; `processes` still counts them all.
pub const MAX_MEMBERS: usize = 32;

/// A node's process tree, read every 5 s from the spawn until the run is finalized or a
/// reader panics (the ResourceHub, step 6); the `node_resources` event and
/// `get_node_resources` carry it. `None` on the wire while the node has no run, and after a
/// reader panic until the next run. Counters are cumulative since the spawn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeResources {
    /// The supervisor's run id: counters restart when it changes.
    pub run: u64,
    pub at: SystemTime,
    /// The probe's `spawned_at`: when the supervisor saw the spawn, on the wall clock. The run
    /// has lasted `at − spawned_at`, a sleep of the computer included.
    pub spawned_at: SystemTime,
    /// Monotonic seconds since the spawn: the base of every rate. It stops while Linux or
    /// macOS sleeps, so it is the run's awake time, not its length.
    pub run_secs: f64,
    /// What the figures mean (the UI's labels).
    pub platform: Platform,
    /// User plus system CPU of the whole tree, exited processes included. Never decreases
    /// within a run. 0 while `cpu_cores` is `None` for the whole run.
    pub cpu_secs: f64,
    /// Over the last interval (the first sample: since the spawn); 1.0 = one logical CPU.
    /// `None` when CPU cannot be read (an x86-64 build under Rosetta).
    #[serde(default)]
    pub cpu_cores: Option<f64>,
    /// The live members' memory, summed (see `Platform::memory_label`).
    pub memory_bytes: u64,
    /// The highest this run: exact for one process, a lower bound for several.
    pub peak_memory_bytes: u64,
    /// Windows only: commit charge (`PrivateUsage`), summed.
    #[serde(default)]
    pub committed_bytes: Option<u64>,
    /// Since the spawn (see `Platform::io_label`); `None` when the OS refuses the read.
    #[serde(default)]
    pub read_bytes: Option<u64>,
    #[serde(default)]
    pub written_bytes: Option<u64>,
    /// Live processes in the tree, listed or not.
    pub processes: u32,
    /// `None` on Windows.
    #[serde(default)]
    pub threads: Option<u32>,
    /// Open files on Unix, handles on Windows.
    #[serde(default)]
    pub descriptors: Option<u32>,
    /// Linux only: the soft limit of open files of the process Zeal started, read with the
    /// open files. `None` for `unlimited`, and while that process is not a member.
    #[serde(default)]
    pub fd_limit: Option<u32>,
    /// The process Zeal started first, then the others by start time; at most MAX_MEMBERS.
    pub members: Vec<ProcessUsage>,
}

/// One live process of a node's tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProcessUsage {
    pub pid: u32,
    /// Its parent, when the parent is a member too.
    #[serde(default)]
    pub parent: Option<u32>,
    /// As the OS reports it, cleaned to one line of plain text: `zebrad`, `python3`,
    /// `zebrad.exe`.
    pub name: String,
    pub started_at: SystemTime,
    /// Its own CPU since it started, not its children's.
    pub cpu_secs: f64,
    #[serde(default)]
    pub memory_bytes: Option<u64>,
    #[serde(default)]
    pub read_bytes: Option<u64>,
    #[serde(default)]
    pub written_bytes: Option<u64>,
    #[serde(default)]
    pub threads: Option<u32>,
}

/// The OS the figures come from, so the UI can say what they mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

impl Platform {
    /// "Resident memory (RSS)", "Memory, as Activity Monitor shows it", "Working set".
    pub fn memory_label(self) -> &'static str;
    /// "Disk" on Linux and macOS; "I/O" on Windows, which also counts network and devices.
    pub fn io_label(self) -> &'static str;
    /// "open files" or "handles".
    pub fn descriptors_label(self) -> &'static str;
    /// True on Windows, where the job holds every process the node ever started. On Unix a
    /// process that leaves the group and is orphaned before it is first seen is missed.
    pub fn tree_is_exact(self) -> bool;
}

/// The computer, read every 5 s (the `machine_resources` event, `get_machine_resources`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MachineResources {
    pub at: SystemTime,
    pub logical_cpus: u32,
    /// Busy over the last interval, in logical CPUs (0 to `logical_cpus`); `None` on the
    /// first sample, and on Windows with more than one processor group.
    #[serde(default)]
    pub cpu_busy_cores: Option<f64>,
    pub memory_total_bytes: u64,
    /// Usable without swapping: MemAvailable, PhysicalAvailable, an estimate on macOS.
    #[serde(default)]
    pub memory_available_bytes: Option<u64>,
    /// Linux and macOS.
    #[serde(default)]
    pub swap_total_bytes: Option<u64>,
    #[serde(default)]
    pub swap_used_bytes: Option<u64>,
    /// Windows: CommitTotal and CommitLimit.
    #[serde(default)]
    pub commit_bytes: Option<u64>,
    #[serde(default)]
    pub commit_limit_bytes: Option<u64>,
    /// macOS only.
    #[serde(default)]
    pub pressure: Option<MemoryPressure>,
    /// The volumes that hold a node's data folder, read every minute.
    #[serde(default)]
    pub volumes: Vec<VolumeUsage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    Normal,
    Warning,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VolumeUsage {
    /// For display: a mount point (`/mnt/zcash`) or a volume path (`D:\`).
    pub label: String,
    pub total_bytes: u64,
    /// Available to this user.
    pub free_bytes: u64,
    /// The nodes whose data folder is on it.
    pub nodes: Vec<NodeId>,
    pub measured_at: SystemTime,
}

/// The `node_resources` payload once several nodes run (MULTI-NODE phase 2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeResourcesEvent {
    pub node: NodeId,
    pub resources: Option<NodeResources>,
}
```

In the `events` module:

```rust
pub const NODE_RESOURCES: &str = "node_resources";
pub const MACHINE_RESOURCES: &str = "machine_resources";
```

### launcher-core

```rust
// process.rs
/// What a sampler needs to find a run's process tree. The supervisor publishes it from
/// `install_run` until `finalize`.
#[derive(Clone, Debug)]
pub struct TreeProbe {
    /// The supervisor's run id.
    pub run: u64,
    /// The process Zeal started; on Unix also its process group id.
    pub pid: u32,
    /// Checked against the root's start time at the run's first reading.
    pub spawned_at: SystemTime,
    /// The base of `run_secs`.
    pub spawned: Instant,
    /// Upgraded only for the length of one read.
    #[cfg(windows)]
    pub(crate) job: Weak<windows::Job>,
}

impl ChildHandle {
    /// The only place a probe is made.
    pub fn probe(&self, run: u64, spawned_at: SystemTime, spawned: Instant) -> TreeProbe;
}

// process/windows.rs: the raw job calls stay in this file.
pub struct JobAccounting {
    pub cpu_100ns: u64,
    pub read_bytes: u64,
    pub written_bytes: u64,
    pub total_processes: u32,
}

impl Job {
    /// CPU and I/O of every process ever in the job (JobObjectBasicAndIoAccountingInformation).
    pub fn accounting(&self) -> io::Result<JobAccounting>;
    /// The job's processes, nested jobs included (JobObjectBasicProcessIdList, grown and
    /// retried at most three times).
    pub fn process_ids(&self) -> io::Result<Vec<u32>>;
    /// Whether `process` is in this job (IsProcessInJob).
    pub fn contains(&self, process: BorrowedHandle<'_>) -> io::Result<bool>;
}

// resources.rs
/// A process as the OS has it: the pid and the start time in the OS's unit (Linux ticks
/// since boot, macOS microseconds, Windows 100 ns).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub pid: u32,
    pub start: u64,
}

/// One member as a reader saw it: `id`, `ppid`, `name`, `started_at`, `cpu_own_secs`,
/// `cpu_rollup_secs` (Linux cutime + cstime, macOS ri_child_*, 0 on Windows), and the
/// optional memory, peak, committed, read, written, cancelled (Linux: the cancelled writes
/// already taken off written), threads and descriptors.
pub struct MemberReading { /* the fields above */ }

/// Linux: a run's root's bytes read and written (gross) until its exit, from `waitid`'s rusage.
pub struct ExitIo {
    pub read: u64,
    pub written: u64,
}

/// One tick's reading of a tree, before the fold.
pub struct TreeReading {
    pub at: SystemTime,
    pub mono: Instant,
    pub members: Vec<MemberReading>,
    /// Windows: the job's totals, which replace the fold.
    pub job: Option<JobAccounting>,
    /// Linux: the root's soft limit of open files, read when the open files are counted.
    pub fd_limit: Option<u32>,
}

/// One tree to read in a `Reader::trees` call.
pub struct TreeRequest {
    pub probe: TreeProbe,
    pub sticky: Vec<Identity>,
    /// Whether to count the open files: the Linux reader lists the `fd` folders only when it
    /// is set, and its members then carry no count; the other readers count them every time.
    pub descriptors: bool,
}

pub trait Reader: Send + Sync + 'static {
    /// Reads the probe's tree. `sticky` holds the identities seen as members before.
    fn tree(&self, probe: &TreeProbe, sticky: &[Identity]) -> io::Result<TreeReading>;
    /// Every tree of one tick, one result per request in order. The default calls `tree`
    /// for each (macOS, Windows, test fakes); the Linux reader serves them from one scan.
    fn trees(&self, requests: &[TreeRequest]) -> Vec<io::Result<TreeReading>>;
}

pub trait MachineReader: Send + Sync + 'static {
    fn machine(&self) -> io::Result<MachineReading>; // CPU counters, memory, swap or commit, pressure
    fn volume(&self, dir: &Path) -> io::Result<firstrun::Volume>;
}

// resources/fold.rs (pure)
pub(crate) enum Rollup {
    /// Windows: the job keeps the totals.
    JobTotal,
    /// Linux CPU and I/O, macOS CPU: a reaped child's total moves into its parent.
    IntoParent,
    /// macOS I/O: a departed member keeps what it had when last seen.
    LostOnExit,
}

pub(crate) struct Fold {
    // run id, root identity, last seen per identity, departures pending for one tick,
    // lost CPU and bytes, published totals, peak, the previous (Instant, cpu) for the rate
}

impl Fold {
    pub(crate) fn new(probe: &TreeProbe, cpu: Rollup, io: Rollup) -> Self;
    pub(crate) fn sticky(&self) -> Vec<Identity>;
    pub(crate) fn fold(&mut self, reading: TreeReading) -> NodeResources;
}

// firstrun.rs
pub struct Volume {
    /// The device number on Unix, the volume path on Windows.
    pub key: String,
    pub label: String,
    pub available: u64,
    pub total: u64,
}
```

## UI

### What the UI shows, and what it leaves out

- **Smoothed values.** Tiles and tables show rates over the last minute, the average
  Resource Monitor uses. Charts plot the stored history's points in the range: a row every
  10 s up to 6 h, one every 10 minutes for All, at most 720 an answer; the sparklines and
  the charts' Table view thin to `charts::MAX_POINTS` (60).
- **Stable order.** The process table is in tree order (the root, then children by start
  time) and is never re-sorted by load.
- **Tones.** Only the Memory tile and the existing Disk tile take a tone, and only from the
  verdict's rules (see [Health](#health)). CPU, I/O and process figures never warn.
- **Labels.** The card's subtitle says once what each OS measures, instead of a note on
  every number.
- **No fake zeros.** The card stays hidden until a node has its first sample. A stopped
  node shows muted last-run values, never live-looking zeros.
- **Computer-wide facts appear once:** in the card's footer on one node, in the overview's
  strip with several.
- **Units.**
  - Memory uses binary units with their names: 16 GiB of RAM reads "16 GiB", which is the
    number the OS tools show.
  - Disk figures keep the decimal `format::bytes` ("212.4 GB"), so on one card "GB" never
    means two things.
  - Cores have one decimal ("2.4 cores"), and two below 0.1 ("0.05 cores").
  - Shares follow `format::percent`'s style ("30 %").

### Each node's Resources card

`ui/src/pages/dashboard/resources.rs`, `ResourcesCard(dash: Dash)`. It sits after the chart
grid (`dashboard.rs`, `chart-grid`) and before `<ActivityRow>`, so the dashboard's range
control scopes its charts. Every node kind gets it: it needs neither RPC nor metrics, and it
keeps working while a node's RPC is silent.

```text
  Resources                         zebrad and the processes it started · every 5 s
  Resident memory (RSS) · disk bytes at the storage layer

  +------------------+ +------------------+ +----------------------+ +----------------+
  | CPU              | | Memory           | | Disk                 | | Processes      |
  | 5.6 cores        | | 6.1 GiB          | | 35 MB/s read         | | 1 process      |
  | 70 % of 8 CPUs · | | 38 % of 16 GiB · | | 95 MB/s written      | | 68 threads     |
  | syncing uses     | | peak 6.4 GiB     | | 12.3 GB read,        | | 412 open files |
  | every CPU    ~~~ | |              ~~~ | | 40.1 GB written  ~~~ | |                |
  +------------------+ +------------------+ +----------------------+ +----------------+
  [ CPU: this node / whole computer ] [ Memory: this node / in use ] [ Disk: read / written ]

  Process   PID     CPU    Memory    Read      Written   Threads  Started
  zebrad    4242    5.6    6.1 GiB   35 MB/s   95 MB/s   68       10:42

  This computer: 8 CPUs, 81 % busy · 16 GiB, 4.7 GiB available · swap 0.3 of 2 GiB ·
  212.4 GB free on the data disk
```

- **Subtitle.** "zebrad and every process it started" on Windows, where the job is exact.
  On Unix it reads "zebrad and the processes it started". Other kinds show their root
  process's name. Below it, a basis line from `Platform`:
  - "Resident memory (RSS) · disk bytes at the storage layer";
  - "Memory as Activity Monitor shows it";
  - "Working set · I/O counts files, network and devices".
- **Tiles** (`StatTile` with a `Sparkline`):

  | Tile | Value | Detail |
  | --- | --- | --- |
  | CPU | `5.6 cores`, over the last minute | `70 % of 8 CPUs`, then `syncing uses every CPU` while the node syncs, otherwise `2.1 on average this run`. |
  | Memory | `6.1 GiB` | `38 % of 16 GiB · peak 6.4 GiB`; on Windows also `· 7.0 GiB committed`. |
  | Disk (I/O on Windows) | `35 MB/s read · 95 MB/s written`, over the last minute | `12.3 GB read, 40.1 GB written this run`; on Windows `files, network and devices`. |
  | Processes | `1 process · 68 threads` (Windows: `1 process`) | `412 open files` or `1,204 handles`. |

- **Charts.** Three `LineChart`s on the existing range control. Each starts from zero.

  | Chart | Series | Unit |
  | --- | --- | --- |
  | CPU | "This node" (series 1, area), "Whole computer" (muted) | cores |
  | Memory | "This node", "In use on this computer" (total − available, muted) | GiB |
  | Disk or I/O | "Read" (series 1), "Written" (series 2) | MB/s |

  The lines come from the stored history (`get_series`): a stop, or no row for more than 3
  of its steps (Zeal closed, the computer asleep), leaves a gap, and a rate is never taken
  across one, so the first point after it is a gap too. Each rate is over its own row's
  interval, never a run's lifetime average, also where the range begins mid-run. The two
  lines of a chart share one time axis, from the first drawn point; a line with no point at
  a time the other has is drawn through it, and a line with fewer than two drawn points is
  left out. A chart is built again only when the Dashboard's answers bring new
  points or the range changes. The empty text reads "Measuring… updates every 30 s" until
  the Dashboard's first answer and while the node runs (a run's first rate is a gap, so its
  rows take 20 s or more to draw); a node with no live run whose lines have no point in the
  range reads "No samples in the last hour" (`resource_chart_empty_text`).
- **Process table** (`chart-table`, captioned "Processes of this node").
  - Columns: Process (indented under its parent), PID, CPU (cores over the last minute),
    Memory, Read and Written (over the last minute), Threads, Started (`10:42`, or
    `3 Dec, 10:42` for a process started on an earlier day than the sample).
  - It is in tree order. zebrad is one row, or two while a block notify command runs; a
    wrapper shows its children. Past `MAX_MEMBERS` it ends with "and 12 more".
  - At narrow width only Process, CPU and Memory remain.
  - It is hidden while the node is stopped.
- **Stopped.**
  - The tiles go muted and show "—" with the last run: "last run: average 2.1 cores · peak
    6.8 GiB · read 1,234.5 GB, wrote 340.2 GB · 3 h 12 min". The length is on the wall
    clock, from the spawn (`spawned_at`) to the last sample, so a run that spanned a sleep
    reads as long as it lasted; the average cores are over `run_secs`, the time it was awake.
  - The charts keep the history, with a gap at the stop.
- **Footer.** The machine summary for a single node, as in the sketch. On Windows it adds
  "committed 14.1 of 24 GiB"; on macOS "memory pressure normal".
- **Elsewhere on the dashboard.**
  - The existing Disk tile (`tiles.rs`) adds "· 212.4 GB free" to its detail, and takes
    its tone from `DISK_RULES`.
  - The node card's "State memory" row adds "(of 6.1 GiB in use)". This is the cross-check
    that zebrad's own figure is a lower bound.
- **Text helpers.** `cpu_detail`, `memory_detail`, `io_value` and `last_run_text` are pure
  and tested natively.

### Chart code: two additive changes

Every existing chart keeps its output byte for byte, because the default unit is `Count`.

1. **A unit.**
   - `charts::Unit` has four values: `Count` (the default, today's labels), `Cores`,
     `Memory` (binary units, ticks on whole GiB or MiB, so the axis reads "2 GiB, 4 GiB"
     and not "2.15B") and `BytesPerSec` (decimal).
   - It has three methods: `ticks(lo, hi)`, `short(v)` for the end label and `full(v)` for
     the tooltip, the table and the aria summary.
   - `geometry` and `summary` take the unit. `LineChart` gets `#[prop(optional)] unit:
     Unit`, and `line_chart::whole` becomes `unit.full`.
2. **Gaps.**
   - `line_path` starts a new subpath after a non-finite value instead of writing "NaN"
     into the SVG, and `area_path` closes each finite run on its own.
   - The end label uses the last finite value, and the tooltip shows "—".
   - This also fixes the NaN paths that any chart could write today.

New format helpers: `format::mem_bytes` ("6.1 GiB"), `format::cores` ("2.4 cores") and
`format::share` ("30 %").

### State and histories (pure Rust, tested natively)

- **`NodeState`** (`node_state.rs`) gains `resources: RwSignal<Option<NodeResources>>`,
  `resource_history: RwSignal<ResourceHistory>` and `record_resources`, which pushes and
  then sets, like `record_metrics`. `apply_tick` files a tick's `ended` sample with
  `ResourceHistory::push_ended` before it records the tick's `resources`.
- **`AppState`** (`app.rs`) gains `machine: RwSignal<Option<MachineResources>>` and
  `machine_history: RwSignal<MachineHistory>`.
- **Subscriptions.** Two more `subscribe_then_fetch` blocks feed these signals, and
  `subscribe_extra` adds `on_extra_node_resources` for the mock's `?herd` and `?tree`
  nodes.
- **`ui/src/resource_history.rs`:**
  - **Size.** `MAX_SAMPLES = 180`, which is 15 min of 5 s samples (4 h until the charts
    moved to the stored history), counted rather than aged out, so a stopped node keeps its
    last run's. The last 12 samples (one minute) keep their member
    lists. Older ones shrink to `Point { at, run, run_secs, cpu_secs, memory, peak, read,
    written, processes }`, as `MetricsHistory` reduces every snapshot to `KEPT_FAMILIES`.
  - **Rates.** `cpu_cores(span, now)` is ΣΔcpu ÷ ΣΔrun_secs within runs, and
    `io_rates(span, now)` gives bytes per second. An interval longer than `GAP` (15 s) of
    the run's time is left out (`spans_gap`): the UI missed the samples in it, as a hidden
    page gets no tick, and its earlier end may lie long before the minute. Without another
    interval, CPU is the newest sample's own `cpu_cores` and I/O has no rate until the next
    sample. A sleep of the computer on Linux or macOS is no gap, since `run_secs` stops
    with it.
  - **Charts.** `chart(kind, span, now, &MachineHistory) -> ChartData` puts NaN at a run
    boundary or a gap of more than 15 s, and gives the sample after a gap no rate.
    `spark(kind, span, now)` covers the current run only, and leaves out a rate over a gap,
    which it cannot draw. Both take each rate over the interval that ends at its sample, and join an
    interval under `MIN_INTERVAL_SECS` (2.5 s) to the one before it: a run's final reading
    can come milliseconds after a tick's.
  - **Table and summary.** `process_rates()` gives cores and bytes per second per
    identity over the kept minute. `last_run()` gives
    `RunSummary { started_at, ended_at, length, avg_cores, peak, read, written }`:
    `started_at` is the newest sample's `spawned_at`, and `length` is `at − spawned_at`, at
    least the run's `run_secs` (a wall clock stepped back since the spawn).
- **`ui/src/machine_history.rs`** follows the same pattern, with `busy_cores(span, now)`
  and the sustain helpers the rules need: `available_below_for`, `pressure_at_least_for`,
  `commit_above_for`, and an `Episode` type for the leave margins.

### Overview (`ui/src/pages/overview.rs`)

```text
  This computer · CPU 63 % of 16 · Memory 19.4 of 32 GiB in use (12.6 GiB available) · Swap 0.3 GiB
  /             212.4 GB free of 1,000.2 GB     Zebra · Mainnet
  /mnt/zcash  1,834.5 GB free of 4,000.8 GB     Zakura · Mainnet, Zaino · Mainnet, zcashd · Mainnet
                                                and 2 Testnet nodes

  Mainnet · 4 nodes · 3 running · 1 stopped  Show: [CPU] Memory  [Start all] [Stop all] [+ Add node]
  +-----------------------------+ +-----------------------------+ +---------------------+
  | * Zebra · Mainnet    zebrad | | * Zakura · Mainnet   zakura | | o zcashd · Mainnet  |
  | Syncing 94.5 %              | | Catching up                 | | Stopped 2 days ago  |
  | 5.6 cores · 6.1 GiB    ~~~~ | | 3.2 cores · 4.4 GiB    ~~~~ | |                     |
  +-----------------------------+ +-----------------------------+ +---------------------+
```

- **Network scope.** The sidebar's Mainnet and Testnet tabs scope the overview
  (`AppState.network`, `AppState::scoped_nodes`), as they scope its cards, `PortsTable` and
  `FoldersTable`, so the cards' resource lines and the `ResourcesTable` node rows cover only
  the shown network's nodes. The sketch shows the Mainnet tab.
- **`MachineStrip`** sits above the cards. It is about the computer, so it shows on both
  tabs. It holds one sentence about the computer, which counts every process, and then one
  line per volume. Each volume line names the shown network's nodes on it, stopped ones
  included, and counts the others ("and 2 Testnet nodes"). On Windows the sentence adds
  "Committed 14.1 of 24 GiB"; on macOS "Memory pressure: normal". It takes the warning tone
  while rule 20's condition holds, so that machine-wide fact shows once, here.
- **`NodeCard`** gains a line: "5.6 cores · 6.1 GiB" while running, or "last run: peak
  6.8 GiB" when stopped. A stopped node with no run since the launcher opened shows no
  resource line. It also gets a 120×32 sparkline of the last 15 minutes. A "Show:
  CPU | Memory" control in the overview head switches every card's sparkline; it reuses the
  `RangeControl` pattern.
- **`ResourcesTable`** sits beside `PortsTable` and `FoldersTable`.
  - Columns: Node, CPU, Memory, Disk I/O, Processes, Free on its disk.
  - It lists the shown network's nodes, then one row for the other network's nodes
    ("Testnet nodes (2)"). It ends with an "Other programs (Zeal included)" row and a "This
    computer" row, from one-minute averages, so its rows add up to the computer.
  - The pure
    `other_programs(machine: &MachineHistory, nodes: &[&ResourceHistory], now) -> (f64, u64)`
    takes CPU from `busy_cores` and each node's `cpu_cores` over the last minute, and memory
    from the newest samples. It is clamped at zero. It is given every node of both networks
    (`AppState.nodes`), not only the shown network's, so Zeal's own nodes never count as
    other programs.
- **No stacked per-node charts.** They need a colour per node, and only three series
  colours exist (`charts.css`); they are left for later.

### Copy summary and diagnostics

`summary_text` (`health.rs`) adds two lines after "State on disk":

```text
Resources: 5.6 cores (70 % of 8) · 6.1 GiB, peak 6.4 · 1 process · 35 MB/s read, 95 MB/s written
This computer: 8 CPUs · 16 GiB, 4.7 GiB available · 212.4 GB free on the data disk
```

`copy_diagnostics` adds the same facts through `diagnostics::resources_section`, with one
line per process.

### Mock data (`ui/src/mock/resources.rs`)

- **Shape.** The module is pure and answers through `api::mock_handler`, so every payload
  takes the real JSON round trip. Its jitter comes from a hash of the tick, not
  `Math.random`, so it runs under `cargo test`.
- **The computer.**
  - 8 logical CPUs and 16 GiB. With `?herd` it has 16 CPUs and 32 GiB, so the herd fits
    without a memory warning.
  - Other programs use 0.6–0.9 cores and 5.2 GiB. Swap is 0.3 of 2 GiB.
  - Volumes reuse the mock's constants:
    - `/` holds `DEFAULT_DATA_DIR`, with 212.4 GB free (`FREE_AT_DEFAULT`) of 1 TB;
    - `/mnt/storage` (`PICKED_DATA_DIR`) has 1,834.5 GB free of 4 TB;
    - `/mnt/zcash` holds the herd's folders.
- **The primary zebrad.**
  - It has its own 5 s interval. It publishes while `status.pid` is set, through Starting,
    Running and Stopping. It is not gated on Running like `tick_stats` (`mock.rs:606`).
  - Starting (the first 10 s): 1.1 cores and 180 MB/s read, for the database open.
  - Syncing: 5.6 ± 0.8 cores, 35 MB/s read and 95 MB/s written. Memory climbs from 2.4 to
    6.4 GiB over 30 minutes, then moves in a ±0.3 GiB sawtooth. It always stays above the
    mock's 1.62 GB of state memory (`mock/metrics.rs`).
  - At the tip: 0.25 cores, 3.2 GiB and 0.4 MB/s written.
  - Stopping: 0.6 cores.
  - Always 68 threads and 412 open files.
  - Under existing flags: `?stalled` gives 0.1 cores and almost no I/O; `?nopeers` gives
    0.1 cores; `?crashloop` restarts the run counters with each run.
- **`?herd`.**
  - Zebra · Testnet, at the tip: 0.15 cores, 1.9 GiB.
  - Zakura · Testnet, pruned, at the tip: 0.1 cores, 1.2 GiB.
  - Zakura · Mainnet, catching up: 3.2 cores, 4.4 GiB.

New flags. Each goes into `Flags`, the module's flag table, `ui/README.md` and
`flags_are_read_from_the_query`.

| Flag | Effect |
| --- | --- |
| `?tree` | Adds a Zebend · Mainnet node: a `python3` supervisor (0.05 cores, 40 MiB) → four `python3` services (`sync`, `rpc`, `mempool`, `follow`), each in its own session, using 3.3 cores and 2.6 GiB together. |
| `?os=macos`, `?os=windows` | The platform's labels and fields (pressure on macOS; commit, handles and no threads on Windows). Linux is the default. |
| `?backfill` | Replays 40 minutes of resource and machine samples at load, with the run started 45 minutes ago, so charts and sustained rules show at once. Mock-only. |
| `?lowdisk` | The data volume has 1.4 GB free: rule 19, Problem. |
| `?lowdisk=low` | 12 GB free: rule 19, Attention, after a minute (at once with `?backfill`). |
| `?lowmem` | Other programs leave 4 % available, implying `?backfill`: rule 20, Problem. |
| `?lowmem=low` | 8 % available (warning pressure on macOS): rule 20, Attention. |
| `?lowmem=commit` | Windows, implied: the memory available as usual, the commit charge at 96 % of its limit: rule 20, Problem, for the commit charge. |
| `?lowmem=restart` | As `?lowmem` on an 8 GiB computer, where the syncing zebrad holds most of the memory: rule 20, Problem, with Restart. |
| `?nofit` | 40 GB free while syncing Mainnet, beside the mock's 248.3 GB state (`SYNCED_STATE_BYTES`): rule 21, Attention. |

## Health

### Which facts may raise a verdict

Only three resource facts can raise a verdict, and each names something the user can act
on:

- the free space on the node's data volume;
- the computer's available memory, or the pressure level on macOS and the commit charge on
  Windows;
- on Mainnet zebrad while syncing, whether the chain will fit.

CPU, I/O, process counts, descriptors and the node's own memory size never raise one. They
appear only as context in a reason.

`HealthInput` gains one nested field, `resources: ResourceInput`. To fill it,
`with_health_input` (`dashboard.rs`) borrows four more signals: the node's `resources` and
`resource_history`, and the app's `machine` and `machine_history`.

```rust
pub struct ResourceInput<'a> {
    pub node: Option<&'a NodeResources>,
    pub history: &'a ResourceHistory,
    pub machine: Option<&'a MachineResources>,
    pub machine_history: &'a MachineHistory,
}
```

The node's volume is the entry in `machine.volumes` that lists its id. The new rules are
numbered 19 and up, so existing numbers and `PEER_RULES = [8, 12]` stay valid. They are
evaluated where a cause comes before its symptom, and the page specification's rule table
gains their rows.

### Rules

| Rule | Level | When | Clears when | Action |
| --- | --- | --- | --- | --- |
| 19 Disk almost full | Problem | Under `DISK_FULL_BYTES` (2 GB) free on the newest volume reading | Above 3 GB | Open data folder (new `Action::OpenDataFolder`, via the existing `OpenTarget::DataDir`) |
| 19 Disk space low | Attention | Under min(5 % of the volume, 20 GB) free for `DISK_LOW_FOR` (1 min) | 1 GB above the threshold | Open data folder |
| 20 Memory nearly exhausted | Problem | Linux, Windows: under 5 % available for 2 min. macOS: pressure Critical for 1 min. Windows also: commit above 95 % of the limit for 2 min. | Above 7 %; pressure below Critical; commit under 93 % | Restart, offered only when this node uses at least half the computer's memory |
| 20 Memory low | Attention | Linux, Windows: under 10 % available for 5 min. macOS: pressure Warning for 1 min. | Above 12 %; pressure Normal | The same |
| 21 The chain may not fit | Attention | Mainnet zebrad, not at the tip: free space + the state size (`zebra_state_rocksdb_total_disk_size_bytes`) under `LOW_SPACE_BYTES` (300 GB) × 1.05, for 1 min | Above × 1.10 | Open data folder |

- **Order.**
  - Rules 19 and 20 at their Problem level ("Disk almost full", "Memory nearly exhausted")
    run first in the running chain, before rule 7 (RPC silent): a full disk or exhausted
    memory is what makes RPC go quiet and the sync stall.
  - Their Attention level ("Disk space low", "Memory low") causes none of that: 15 GB free,
    or under 10 % available for a whole Mainnet sync on an 8 or 16 GiB computer, leaves the
    peers, the RPC and the sync alone. So they run after rule 15, before rule 21, and never
    hide a running problem such as "No peers" and its actions.
  - Rule 21 is forward-looking, like the end-of-support warning, so it runs after rule 15
    and before rule 16.
- **Staleness.** Rule 20 needs a computer sample younger than `STALE_AFTER` (45 s), and
  rules 19 and 21 a volume reading younger than three of its 60 s intervals.
- **A moved data folder.** Rules 19 and 21 read only the volume the node's data is on now:
  the newest run of its readings with the newest one's label. After the data folder moves
  to another volume, their episodes start afresh there; the old volume's readings would
  have kept its problem going on the new one, which never crossed the threshold. The exit's
  disk sentence reads every reading, as the crash may have come before the move.
- **Past the 4 h kept.** The computer's history keeps 4 h of samples, but it carries the
  episodes of rules 19 and 20 past the samples it lets go, so a problem or a warning inside
  its leave margin ends only at a reading past it, however long it holds, and its "for N"
  can pass 4 h. Judged on the samples kept, 4 h at 6 % available after 2 min under 5 %
  turned "Memory nearly exhausted" into "Memory low", though memory never went above 7 %.
  Rule 21 adds the node's state size from its metrics history, which keeps 4 h too, so it
  is judged on the readings kept: after 4 h inside its margin it is judged against its entry
  threshold again.
- **Reasons** name the facts:
  - "1.4 GB free on the disk with this node's data (/mnt/zcash). zebrad stops when a write
    fails; free some space or move the data folder."
  - "This computer has 0.6 of 16 GiB available (4 %) for 3 min; Zebra · Mainnet uses
    9.8 GiB of it."
  - "Mainnet needs about 300 GB. This node holds 248.3 GB and its disk has 40.0 GB free."
- **The Restart condition** follows zebra#9699: zebrad used about 7 GB during a Mainnet
  sync on an 8 GB machine, and 1.3 GB after a restart.
- **Other kinds.** Rule 21 skips other kinds and networks until their adapters carry an
  expected size (open question 4).
- **Tile tones.** `DISK_RULES = [19, 21]` sets the existing Disk tile's tone, and
  `MEMORY_RULES = [20]` the Memory tile's. Both sit beside `PEER_RULES` (`tiles.rs`), so
  tiles and verdict cannot disagree.

### Exit context, without new exit classes

Rules 2 (failed), 3 (backoff) and 15 (restarted after a crash) gain one sentence each, from
data the UI already keeps:

- **Memory.** An unrequested exit "killed by signal 9" while the computer had under 5 %
  available, or Critical pressure, in the minute before `last_exit.at`. The added sentence:
  "The computer was almost out of memory just before; the system may have stopped it." The
  Linux OOM killer and macOS jetsam both send `SIGKILL`.
- **Commit (Windows).** A crash while commit was above 95 % of the limit adds: "Windows was
  almost out of memory to commit just before."
- **Disk.** A crash with under 2 GB free on the last volume reading adds: "Only 1.2 GB was
  free on its disk."

`ExitClass::DiskFull` and `ExitClass::OutOfMemory`, read from log lines, are open
question 3.

### Staying quiet during the initial sync

- **CPU and I/O never raise a verdict**, at any stage. While syncing, zebrad uses every
  core by design: the 7.0.0 fixture log shows a 32-thread rayon pool. Its I/O is heavy for
  the same reason. The CPU tile says so in its detail.
- **Disk and memory rules stay on during the sync**, because that is when they bite:
  zebra#9699 happened during a Mainnet sync. Each has a sustain time and a leave margin.
  Only `DISK_FULL_BYTES` fires on a single reading, because a free-space reading is exact
  and the next write may fail.
- **"The chain may not fit" never projects the sync's growth rate**, which is huge and
  temporary. It compares against the expected final size.
- **No "disk fills in N days" projection.** It needs at least 6 h of history at the tip
  (node-exporter's pattern), and the UI keeps only 4 h. It waits for persisted history
  (open question 1).
- **No "busy at the tip" rule.**
  - At the tip, a node that serves Zaino, Zallet or a wallet's rescan is busy for good
    reason. So in the multi-node setups this design is for, such a rule would be noise.
  - node-exporter rates sustained CPU as `info`.
  - A stuck syncer is already caught by rule 9 (stall) and rule 8 (no peers).
- **Machine-wide facts show once.**
  - The memory verdict goes only on the largest memory consumer among the running nodes
    of both networks, which keeps it until another uses clearly more, so it never moves
    back and forth between two nodes that use about as much; the overview strip carries it
    for the rest, on either tab.
  - Disk verdicts go only on the nodes whose data is on that volume.
- **No desktop notifications** in this design.

## Testing

All tests are native, and CI runs them on ubuntu-24.04, macos-15 (arm64, so the 125/3
timebase path runs) and windows-2025 (`ci.yml`).

### Backend unit tests (no processes)

- **`resources/procfs.rs`,** on fixture text (compiled and run on every OS):
  - `stat` with the comm `) weird (name` and with spaces;
  - a `stat` and a `status` whose comm holds a newline, a tab and a multi-byte character
    cut at 15 bytes;
  - a zombie's `status` without `VmRSS`;
  - `io`;
  - `/proc/stat` with its cpu line and btime;
  - `meminfo`;
  - `limits` with a soft limit of open files that is a number, `unlimited`, over `u32`, or
    malformed.

  Captures from a Mainnet-syncing zebrad 7.0.0 go under
  `crates/launcher-core/tests/fixtures/proc/`, documented in the fixtures README like the
  metrics page.
- **`resources/fold.rs`, membership.**
  - Group members are found.
  - A child that left the group is found by its parent link.
  - A reused pid under a dead parent is rejected by start time.
  - A sticky member stays after it is orphaned.
  - Kernel threads (pgrp 0) are excluded.
- **`resources/fold.rs`, the fold.**
  - A reap by a member leaves the total unchanged (the worked example).
  - A torn read neither dips nor counts twice: the child is gone but the parent's rollup
    has not grown yet.
  - An orphan reaped outside the tree keeps its seen part in `lost`.
  - A Linux auto-reap is held for one tick and then moved to `lost`.
  - On macOS, a member's I/O goes to `lost` when it exits.
  - A member missing from readings and back within a minute had not left: what it lost,
    what it claimed, and what went to `lost` beneath it while it was missing are given back.
  - Windows job totals pass through.
  - A new run resets the counters.
  - Every sample carries the probe's `spawned_at`, across a sleep that `run_secs` misses.
  - An unreadable field keeps its last value in the totals.
  - A reading that lists no member's open files, with none refused, keeps the last count and
    the last soft limit of open files.
  - The peak follows its rule.
- **`resources.rs`, the machine sampler with a scripted `MachineReader`.**
  - The machine's busy cores come from two readings.
  - A hung volume read does not block the CPU and memory ticks, nor the other folders'
    volumes, also after its folder leaves the list.
  - Volumes are grouped by device and list their nodes.
- **`resources/hub.rs`, the hub with a fake `Reader`.**
  - A node without a run has no sample and is not read; a run that ends before the hub
    follows it is read once, by its final reading.
  - A new run is read at once, alone, then on the shared tick, where three nodes cost one
    `trees` call. A hub without Zeal's row closes it.
  - A run read a millisecond before a tick waits for the next one: its first two readings
    are at least half an interval apart.
  - A new run starts a new fold.
  - A read that spans a probe change is dropped.
  - A slow reader does not pile up reads.
  - Errors do not end sampling; a panic stops only its node, until the node's next run.
  - The open files are listed every 6th tick (the fold's tests keep the count between).
  - A soft limit of open files that rises from 1,024 to 16,384 between two listings shows
    16,384 after the second.
  - A node whose probe closes, or whose receivers are gone, is dropped.
  - The hub's warnings name the node's current id.
- **Supervisor** (`tests/supervisor.rs`).
  - `watch_probe()` is `Some`, with the same pid as `Status.pid`, from Starting until
    `finalize`, and then `None`.
  - Run ids increase across restarts.
  - Windows: after `finalize` the `Weak` no longer upgrades, and the
    `FAKE_ZEBRAD_LINGER_MS` grandchild dies promptly (kill-on-close is not delayed).
- **launcher-types:** serde round trips, `Platform`'s wire names, and samples missing
  their optional fields still deserialize.
- **`diagnostics.rs`:** the text of the resources section.

### Live tests (`crates/launcher-core/tests/resources.rs`)

They use `support/helpers.rs`, a 200 ms interval and `watch::Receiver::wait_for`. Each test
samples its fake-zebrad through a hub of its own (`spawn_hub` with `platform_reader()`),
with a `FinalReadings` channel made before the supervisor, as a node's runtime does it, so
the hub takes each run's final reading.

New fake-zebrad modes, documented in its mode table:

| Variable | Effect | Test |
| --- | --- | --- |
| `FAKE_ZEBRAD_BURN_MS=1500` | One thread spins after `Starting zebrad` until it has used 1.5 s of CPU time, however loaded the computer is. | `cpu_secs` ≥ 0.8; some sample has `cpu_cores` of at least half the run's average, `cpu_secs / run_secs`. |
| `FAKE_ZEBRAD_ALLOC_MB=128` | Allocates, touches every page, holds until exit. | Memory ≥ 100 MiB; peak ≥ memory. |
| `FAKE_ZEBRAD_WRITE_MB=32` | Writes under `CARGO_TARGET_TMPDIR`, on a real disk rather than a tmpfs `/tmp`, then `sync_all`. | `written_bytes` ≥ 32 MB (lenient on Windows, where pipes count). |
| `FAKE_ZEBRAD_CHILD=busy` | A `fake-zebrad child` that spins 500 ms of CPU time and lives 10 s, waited for. | 2 processes while it lives; `cpu_secs` does not drop after it exits (Linux `cutime`, macOS `ri_child_*`, Windows job). |
| `FAKE_ZEBRAD_CHILD=session` | The child calls `setsid()` first, like Zebend's services. | It is a member: by parent link on Unix, by the job on Windows. |
| `FAKE_ZEBRAD_CHILD=short` | A child that spins 100 ms of CPU time and exits; this test samples every 3 s, so the child falls between the spawn's sample and the first tick, with seconds to spare. | Its CPU is still counted; it is never listed. |
| `FAKE_ZEBRAD_CHILD=late` | A child that spins 500 ms of CPU time and exits; fake-zebrad reaps it 15 s later. | `cpu_secs` counts the child's CPU once on every OS. |
| `FAKE_ZEBRAD_NOFILE=2000` | Unix: 2 s after `Starting zebrad`, sets its own soft limit of open files to 2,000, under its hard limit, as zebrad raises its own when it opens its database. | Linux (`a_raised_open_file_limit_shows`): every sample's `fd_limit` is this test's own soft limit until 2,000 shows, within 30 s. |
| `FAKE_ZEBRAD_EXIT_AFTER_MS=2500`, with `BURN_MS=1500` and `WRITE_MB=32` | Exits 0 that long after `Starting zebrad`, once the burn and the write are done: between the spawn's reading and the first tick at the real 5 s interval. | Linux (`the_tick_after_a_run_ended_carries_its_final_reading`, bugs-deferred row 8): a `TickBuilder` over the node's watches, built after the spawn's reading and again after the run's end, carries `resources: None` and the run's last sample, its final reading, in `ended`, with `cpu_secs` ≥ 1.4 and `written_bytes` ≥ 32 MiB. |

The ignored real-zebrad contract job (`tests/real_zebrad.rs`) gains one check: on Regtest,
the pinned zebrad's memory is at least its own state memory, it is one process (its Regtest
config sets no `block_notify_command`), and its descriptor count is above zero.

### UI tests (native)

- **`resource_history`:**
  - rates over windows;
  - NaN at run boundaries and gaps;
  - an interval of a few milliseconds (a final reading) joined to the one before it;
  - `process_rates`;
  - `last_run`, whose length counts a sleep and survives a clock stepped back.
- **`machine_history`:** episodes with their leave margins, and a stale sample; the
  episodes it follows past the samples it lets go are the ones over every sample, and a
  moved data folder starts its volume's afresh.
- **Charts:**
  - the `Unit` labels ("6.1 GiB", "2.4 cores", "45 MB/s") and whole-GiB ticks;
  - `line_path` with a NaN gives two subpaths;
  - the end label uses the last finite value;
  - charts with `Unit::Count` are byte-identical to today's.
- **Health,** for each new rule:
  - thresholds, sustain times and leave margins;
  - syncing compared with at the tip;
  - its place in the order (`disk_full_beats_rpc_silent`);
  - the Restart offer and the exit sentences.
- **Overview and text:**
  - `other_programs` clamping;
  - the tile tone sets;
  - the `summary_text` lines;
  - the card's text helpers.
- **Mock:**
  - the flags are read from the query;
  - memory stays above state memory;
  - `?tree` has five processes with the right parents;
  - `?lowdisk` is under `DISK_FULL_BYTES`.

## Dependencies and unsafe code

### What is added

Only cargo features, in `crates/launcher-core/Cargo.toml`. No crate is added, so
`Cargo.lock` does not change (it records no features). cargo-deny sees nothing new: no
licence, no advisory, no duplicate. No pinned tool changes.

```toml
[target.'cfg(unix)'.dependencies]
# "feature": sysconf (CLK_TCK and _NPROCESSORS_ONLN), for the Linux reader.
nix = { workspace = true, features = ["signal", "process", "fs", "feature"] }

[target.'cfg(windows)'.dependencies]
windows-sys = { workspace = true, features = [
    "Win32_Foundation",
    "Win32_System_JobObjects",
    "Win32_System_Threading",
    "Win32_System_Diagnostics_ToolHelp",
    "Win32_Storage_FileSystem",
    # K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX, K32GetPerformanceInfo.
    "Win32_System_ProcessStatus",
] }
```

- **nix 0.31.3** (MIT, already locked). `sysconf` sits behind `#![feature = "feature"]`
  (`unistd.rs:2575`), and that feature has no dependencies (`feature = []`).
- **windows-sys 0.61.2** (MIT OR Apache-2.0, already locked).
  - Everything else is in features already on:
    - JobObjects: `QueryInformationJobObject`, `IsProcessInJob`, both information classes;
    - Threading: `GetProcessTimes`, `GetProcessIoCounters`, `GetProcessHandleCount`,
      `GetSystemTimes`, `GetActiveProcessorCount`, `GetActiveProcessorGroupCount`,
      `WaitForSingleObject`,
      `PROCESS_SYNCHRONIZE`, and `JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION`, which is
      gated on Threading;
    - Storage_FileSystem: `GetVolumePathNameW`, `GetDiskFreeSpaceExW`.
  - `Win32_System_SystemInformation` is not needed, because `GlobalMemoryStatusEx` is not
    used.
- **libc 0.2.191** (macOS, already a dependency for `proc_pidpath`). It binds everything
  needed:
  - `proc_listpgrppids`, `proc_listchildpids`, `proc_pidinfo` and `proc_pid_rusage`;
  - `rusage_info_v4`, `proc_taskallinfo` and `proc_bsdinfo`;
  - `PROC_PIDTASKALLINFO`, `PROC_PIDTBSDINFO`, `SZOMB` and `RUSAGE_INFO_V4`;
  - `sysctlbyname`, `xsw_usage`;
  - `sysconf` and `_SC_NPROCESSORS_ONLN`;
  - `host_statistics` and `host_statistics64`, which are not deprecated.

### Where `unsafe` sits and why

| File | Calls | Why |
| --- | --- | --- |
| `resources/linux.rs` | none | `std::fs` reads and nix's safe `sysconf`; `firstrun.rs` already uses nix's safe `statvfs`. |
| `resources/macos.rs` | `proc_listpgrppids`, `proc_listchildpids`, `proc_pidinfo` (`PROC_PIDTASKALLINFO`, `PROC_PIDTBSDINFO`, `PROC_PIDLISTFDS`), `proc_pid_rusage`, `sysctlbyname` (`hw.memsize`, `vm.swapusage`, `kern.memorystatus_vm_pressure_level`, `sysctl.proc_translated`), `sysconf` (`_SC_NPROCESSORS_ONLN`), `host_statistics`, `host_statistics64`, and three local declarations (below) | libproc and Mach have no safe binding in the tree, and nix's safe `sysconf` has no `_NPROCESSORS_ONLN` on macOS. |
| `resources/windows.rs` | `OpenProcess`, `WaitForSingleObject`, `GetProcessTimes`, `K32GetProcessMemoryInfo`, `GetProcessIoCounters`, `GetProcessHandleCount`, `GetSystemTimes`, `GetActiveProcessorCount`, `GetActiveProcessorGroupCount`, `K32GetPerformanceInfo` | Win32. |
| `process/windows.rs` | `QueryInformationJobObject` (two classes), `IsProcessInJob`, `QueryFullProcessImageNameW` (existing; `image_path`, now shared with the reader) | The job handle stays in this file. |
| `firstrun.rs` | `GetDiskFreeSpaceExW` (existing, now with its total), `GetVolumePathNameW` | Win32. |

Each call follows the house pattern:

- a `// SAFETY:` comment;
- buffers sized from the struct;
- the returned count or length checked;
- handles wrapped in `OwnedHandle` at once;
- variable-length lists grown and retried at most three times.

The local declarations in `resources/macos.rs` (the third, `host_page_size`, came with the
build; see phase 3):

```rust
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
    safe fn mach_host_self() -> libc::mach_port_t;
    fn host_page_size(host: libc::mach_port_t, out_page_size: *mut libc::vm_size_t)
    -> libc::kern_return_t;
}
```

libc 0.2.191 binds the first two but marks them deprecated
(``#[deprecated(since = "0.2.55", note = "Use the `mach2` crate instead")]``,
`src/unix/bsd/apple/mod.rs:4755-4760`), and CI builds with `RUSTFLAGS: -D warnings`
(`ci.yml:17`); it does not bind `host_page_size`. Declaring them locally avoids both an
`#[allow(deprecated)]` and the mach2 crate for three symbols.

### No mutexes

- The ResourceHub is one actor that owns every tracked node's fold; tracks reach it over a
  channel, and the folds never leave it.
- The machine sampler is an actor that owns its state.
- A blocking read takes its inputs by value and returns owned output.
- Outputs are `watch` channels.
- `Arc<Job>` and `Weak<Job>` (reference counts, not locks) are the only shared ownership,
  made in one place, `ChildHandle::probe`.
- The machine sampler's volume read is tracked by a flag the actor owns.
- clippy's `disallowed_types` (`clippy.toml`) stays as it is.

### Rejected

- **sysinfo 0.40.1.** It is MIT-licensed and maintained, its dependencies pass deny.toml,
  and it would need no `unsafe` in Zeal. But its figures differ from the OS monitors', it
  keeps no child rollups, it cannot use the job, and it lists every process on each
  refresh ([Alternatives considered](#alternatives-considered)). The `Reader` trait keeps a
  sysinfo-backed reader possible later, for an OS without a reader of its own.
- the `mach2` crate, for three symbols;
- the `procfs` and `libproc` crates, which have more surface than the parsers they would
  replace;
- a cgroup v2 boundary, because delegation varies across desktop sessions and AppImage
  (unconfirmed);
- `PR_SET_CHILD_SUBREAPER`, because Zeal would then have to reap adopted orphans with
  `waitpid(-1)`, which would steal tokio's child statuses.

## Phases

Each phase is one pull request that ships on its own, with screenshots from the mock
(headless Chromium, the usual workflow).

1. **The Resources card against the mock (UI only).**
   - The launcher-types module and event names.
   - `mock/resources.rs` for the primary node, with `?os=`.
   - The card's four tiles, the process table, the stopped state and the footer line.
   - A minimal `ResourceHistory`: `push`, `latest`, one-minute rates, `process_rates`,
     `spark`, `last_run`.

   Under Tauri the `api.rs` wrappers subscribe to nothing and return `None`, the way
   `extra_nodes()` returns nothing today, so the card stays hidden and nothing changes for
   users. Screenshots: syncing, at the tip, stopped, `?os=macos`, `?os=windows` and a
   narrow window.

   **Built.** As planned, with these differences:

   - `MachineResources` had no `volumes` field and `VolumeUsage` did not exist until phase 5;
     the field defaults on the wire. `NodeResourcesEvent` is not added (phase 7). The card's
     footer line had no free-space part until phase 5.
   - `MemoryPressure::as_str` gives the footer's words; the macOS memory label reads "Memory
     as Activity Monitor shows it", the basis line's wording.
   - `format::mem_bytes` drops a trailing `.0`, so totals read "16 GiB" and a commit charge of
     exactly 7 GiB reads "7 GiB committed".
   - The Disk and Processes tiles show their value on two lines, as in the sketch. The Disk
     tile's sparkline plots the write rate. While stopped, the tiles keep the last run's
     sparklines.
   - The tiles stand four across on a page of 1200 px or more, two across under it and one
     under 640 px, so each of the Disk tile's figures keeps a line. A no-break space joins
     each figure to its unit, so a wider font breaks before the word, not inside the figure.
   - A rate since the spawn, or since a process started, is averaged over at least 1 s,
     like the backend's first CPU rate: the first sample comes within milliseconds of the
     spawn, when the exec may already have read from disk.
   - The one-minute rates count the newest run's samples only, so after a restart the CPU
     and Disk tiles start from the new run, as the sparklines, the table and the totals do.
   - The indent under a parent is visual only, so the Process cell of a child also says
     "started by" its parent to screen readers.
   - "syncing uses every CPU" needs zebrad's own progress lines to say it syncs (syncing,
     slow or close to the tip) and the tree to use half the CPUs or more. zebrad says it
     syncs whenever it is behind the tip, also with no peers, so a stalled node or one
     without peers shows the run's average instead.
   - The footer's busy share was the newest computer sample's (its last 5 s) until phase 4
     brought `MachineHistory` and its one-minute average.
   - The mock has no flag for the tip: its sync reaches the tip after about 47 minutes, when
     the card shows the tip's figures.
   - Two mock flags the design did not plan show the card's other states: `?children`, a
     `block_notify_command` under the primary zebrad whose processes come and go (indented
     rows, an orphan on a line of its own, and "and 11 more"), and `?unreadable`, CPU and
     I/O refused by the OS ("not available", "the system does not report them").
   - The node card's "State memory (of 6.1 GiB in use)" cross-check is in no phase yet and is
     not built.
2. **Live on Linux.**
   - `TreeProbe`, `ChildHandle::probe` and `watch_probe` (`install_run`, `finalize`).
   - `resources/{procfs, fold, linux}.rs`.
   - `ResourceSampler`, and `MachineSampler` with CPU and memory only.
   - The Tauri wiring: `AppState`, the bridge, and the two commands in the three lists.
   - The Copy diagnostics section.
   - The fake-zebrad modes and the tests on ubuntu-24.04.
   - A debug log line with each tick's read time.

   The macOS and Windows readers return "unsupported", so the card stays hidden there.
   Ships: Linux users see their zebrad's CPU, memory, disk I/O and processes. Screenshot:
   the app under `cargo tauri dev` with `FAKE_ZEBRAD_BURN_MS`.

   **Built.** As planned, with these differences:

   - `TreeProbe` holds the run id, the pid and the spawn on both clocks; it has no job field,
     and `ChildHandle.job` stays a plain `Job`, until phase 3.
   - `MachineSampler::spawn()` and `spawn_with(interval, reader)` took no data folders, and
     `MachineReader` had only `machine()`, until phase 5 brought the volumes and `DataDir`.
     The data folders come from the registry rather than a mapping in src-tauri (see phase
     5).
   - `TreeReading` has no `job` field and `MemberReading` no commit charge (Windows, phase
     3). The fold has Linux's rule only, CPU and I/O rolling into the parent; the `Rollup`
     modes of macOS and Windows come with their readers. `TreeReading.denied` says which
     fields the OS refused, and the sampler logs each such field once.
   - After the scan, the reader reads each member in tree order, a parent before its
     children. A reap between two reads can then hide a child's time for one reading, which
     the never-decreasing total holds, but never count it twice.
   - A process that is exiting, or a zombie, has no memory map left, and the kernel then gives
     its `io` and `fd` to root. The reader does not count that as the OS refusing the fields:
     the member has 0 open files, and its I/O keeps its last values in the fold. (Counting it
     as a refusal made `reads_this_process` fail now and then, #113, when another test's
     child was a zombie under the test process.)
   - The fold also covers a member that leaves in the same interval as its parent: it is
     checked against the nearest live ancestor, shallowest first, and growth that its
     departures leave unclaimed carries over to the waiting ones. zebrad running a
     `block_notify_command` is the case: `sh` reaps the command and zebrad reaps `sh` within
     one interval, so zebrad's rollup holds both, and the rule above alone (the command has
     no live parent, so its time goes to `lost`) would count the command twice.
   - A member waiting on its parent after such a torn read moves up to the parent's live
     ancestor when the parent leaves before the next reading, and settles after the
     parent's own departure, waiting one more reading if it must. The parent's final total
     holds the member's, so sending the member to `lost` would count it twice; an `sh` that
     ends within a second of its command is the usual case.
   - Waiting members claim an ancestor's growth before members that just left, since their
     reap may be what the reading shows, with one exception: a member that could not claim
     although its parent's departure claimed in the same reading. The parent's total reached
     the rollup without it, so it is an orphan that init reaped, and it claims last. Waiting
     first, it could take the growth of a sibling the ancestor had just reaped, which would
     then go to `lost` while its time is in the rollup.
   - The root's identity stays among the sticky ids after the root exits, so its start
     time is checked once per run.
   - The first reading comes within milliseconds of the spawn, so a run's first rate is
     averaged over at least 1 s. The second comes at least half an interval after the
     first (the ResourceHub, step 3).
   - On a platform without a reader, each sampler publishes `None` after its first attempt
     and stops for good.
   - After a reader panic the sampler publishes `None` while zebrad keeps running, until
     the next run. The card then says "Not measured until zebrad's next run" instead of the
     last-run line, since the newest sample's first process is still the node's pid; the
     mock's `?readerpanic` shows it.
   - `copy_diagnostics` appends the section after the log tails; it gives exact byte counts
     beside GiB.
   - fake-zebrad's `short` child starts 300 ms after `Starting zebrad`, as the sampler's
     reading at the spawn would see it otherwise. `FAKE_ZEBRAD_WRITE_MB` writes next to its
     `-c` config, which the test keeps under `CARGO_TARGET_TMPDIR`, and removes the file
     after `sync_all`: under `cargo tauri dev` that config is the per-user `zebrad.toml`,
     which an installed Zeal shares.
   - The `procfs.rs` tests use literal fixtures written for them; the captures from a
     syncing zebrad 7.0.0 under `tests/fixtures/proc/` are not made yet, and neither is the
     real-zebrad contract check, which needs the pinned zebrad. The live tests are gated to
     Linux.
   - The read costs about 4 µs per process on the computer: 0.6 ms with 150 processes and
     11 ms with 2,600 (release build, Linux 6.6 under WSL2). A periodic full scan with reads
     of known members in between is not needed at those sizes.
3. **macOS and Windows.**
   - `resources/macos.rs` with the local Mach declarations.
   - `Job::{accounting, process_ids, contains}` and `resources/windows.rs`.
   - `ChildHandle.job: Arc<Job>`, with the probe's `Weak`.
   - The machine readers for both OSes.
   - The live tests on macos-15 and windows-2025, including job retention and kill-on-close
     timing.
   - The image-name extraction, if needed, as its own pure-move commit first.

   Before release, test a notarized, hardened-runtime build by hand. Report CPU as "not
   available" under Rosetta until its timebase is checked. Screenshots from both OSes.

   **Built.** As planned, with these differences:

   - `Fold::new` still takes the platform and derives the `Rollup` rules from it: Linux rolls
     CPU and I/O into the parent, macOS CPU only (a member's bytes move to `lost` as it
     leaves, also when its CPU waits on a torn read), and Windows takes the job's totals and
     tracks no departures.
   - `TreeReading.job` is a `JobTotals` of seconds and bytes, defined in `resources.rs`, since
     the reading is built on every OS; `process::windows::JobAccounting` keeps the raw units
     and has no `total_processes`, which nothing reads. A reading without the job's totals
     keeps the last ones.
   - `MemberReading` gains `committed` (Windows' `PrivateUsage`, summed into
     `committed_bytes`), and `MachineReading` gains the commit charge, its limit and the
     pressure level, which the machine sampler now passes on.
   - Under Rosetta the reader reads no CPU times and sets `Denied::cpu`: the sample's
     `cpu_cores` is `None` and `cpu_secs` stays 0, so the CPU tile reads "not available", while
     memory, I/O and the counts are read. The OS refuses nothing there, so the sampler's debug
     line says CPU is not read under Rosetta; the fields the OS refused are named with the
     platform's labels ("I/O" and "handles" on Windows).
   - macOS:
     - The walk down `proc_listchildpids` skips the children of a process that started
       before the process that listed it, since that link is to a reused pid.
     - A zombie, read through `PROC_PIDTBSDINFO`, counts 0 memory, threads and open files,
       with its final times and peak from `proc_pid_rusage`.
     - A member whose `proc_pid_rusage` is refused counts no CPU, since a member's CPU is not
       optional, and marks memory and I/O as refused.
     - In XNU's source, `proc_pidinfo` and `proc_pid_rusage` refuse a process with ESRCH from
       the moment its references drain until it is a zombie, while the list calls still name
       it. Such a member misses a reading, or more when the teardown is slow (closing many
       files on a network volume, say), and is back. So for 12 readings (a minute) the fold
       keeps what went to `lost` by member and reading: a member that is back had not left,
       its part is taken back, and a departure waiting for it is dropped. The fold also keeps
       the members that left in that minute as last seen, and passes them to the reader as
       sticky ids, so one found only by its identity is looked for again. A departure that
       moved up past one that is back (a shell's command whose shell was refused in its exit
       window) anchors on it again with a fresh grace, and claims what its rollup gained
       since it was last seen. So does a departure beneath it that went to `lost` while it
       was missing: the command, when the shell was refused for two readings, or the root's
       child, lost at once while the root was refused. Without this their time would count
       twice. Growth a member claimed while it was missing was another member's, such as a
       sibling's that the same ancestor reaped in that interval. The fold keeps each claim by
       member for the same minute, and gives it back to the ancestor when the member is
       back, so a departure still waiting there claims it; otherwise the sibling's whole time
       would count twice. A sibling that went to `lost` before the member was back stays
       there, which takes the member missing from two readings or more. An identity names
       one process, so what is kept is matched only by that process, and nothing changes on
       Linux.
     - The name is `pbi_name`, or `pbi_comm` where that is empty.
     - The VM statistics are in the kernel's pages, so the page size comes from
       `host_page_size` (libsyscall answers it with `vm_kernel_page_size`): a third local
       declaration, since libc does not bind it.
     - The 32-bit tick counters of `HOST_CPU_LOAD_INFO` wrap after weeks; the sampler then
       gives no busy figure for one interval.
   - Windows:
     - A pid that cannot be opened is skipped; the job's totals count it. So is a process
       that exits during its reads, while a failure of a running one fails the reading. A
       member whose image name cannot be read is named "unknown".
     - The job's accounting is read after the members, so its totals hold at least what they
       read. `Job::process_ids` grows to at most 65,536 pids, and after its last try returns
       what fitted.
     - Members have no parent links (`ppid` 0): the table lists the root and then the others
       by start time, and the mock's `?os=windows` does the same.
     - A process that has exited is not listed, so a child's last interval before its exit
       may go unseen in the table; the job's totals hold it.
     - zebrad starts with `CREATE_NO_WINDOW`, whose hidden console may put a console host
       (`conhost.exe`) in the job (unconfirmed). It is then listed and counted, as Task
       Manager shows it under the program; the live tests leave it out of their counts.
     - A read after the job closed fails with `NotFound`, which the sampler never logs: the
       supervisor clears the probe before it drops the job.
     - With more than one processor group the computer's CPU times are not read
       (`MachineReading.cpu` is `None`), since `GetSystemTimes` covers only the calling
       thread's group while the CPU count covers all of them.
   - Tests:
     - `tests/resources.rs` runs on all three OSes, with each platform's names, thread counts
       and parent links, and so does the registry's test of a sampler per node.
     - The kill-on-close check lives there rather than in `tests/supervisor.rs`, since it
       needs the sampler: a 50 ms sampler runs through the exit drain of a graceful stop
       that leaves a `FAKE_ZEBRAD_LINGER_MS` grandchild, which must die within seconds of the
       finalize instead of after its 30 s. That the `Weak` no longer upgrades is checked
       through the reader, which then fails with `NotFound`, since the field is
       crate-private.
     - Unit tests: `resources/macos.rs` reads its own process, a child by its parent link and
       then as a zombie, the root check, the timebase and the computer; `resources/windows.rs`
       reads a `ping` in a job of its own until the job closes (which kills it), FILETIME
       conversions and the computer; `process.rs` drops a run's handle while a read holds its
       job, and checks that the `ping` in a kill-on-close job ends and one in a job without
       the limit runs on.
   - The unsupported reader stays for other platforms.

   Could not be checked where this was built (Linux under WSL2, with clippy for
   `aarch64-apple-darwin`, `x86_64-apple-darwin` and `x86_64-pc-windows-msvc`). CI's macos-15 and
   windows-2025 runners run the readers' unit tests and the live tests, which check, among
   other things, that libproc's list calls return zombies, that `ri_diskio_byteswritten` counts
   fake-zebrad's `sync_all` writes, that any process may read
   `kern.memorystatus_vm_pressure_level`, and that the job keeps exited processes' CPU.
   Neither checks:

   - a notarized, hardened-runtime build (by hand, before release);
   - the timebase under Rosetta, and `host_page_size` there; CPU reads "not available" until
     then;
   - the macOS available-memory estimate against Activity Monitor;
   - how much network traffic the Windows job's I/O counts;
   - whether `QueryInformationJobObject` fails with `ERROR_MORE_DATA` on a short list (the loop
     handles both answers);
   - whether zebrad's console host is in its job (the tests pass either way);
   - a computer with more than one processor group, whose CPU should read "unknown";
   - the window in which XNU refuses an exiting process, which the fold absorbs;
   - screenshots from both OSes.
4. **History charts.**
   - `Unit` and gap support in the chart code; the existing charts are byte-identical.
   - The three charts.
   - `ui/src/machine_history.rs` with `busy_cores`, and `AppState.machine_history`.
   - The Copy summary lines.
   - `?backfill`.

   Ships: up to 4 h of resource history on the existing range control.

   **Built.** As planned, with these differences:

   - `Unit` has a fourth method, `tick_labels`, the labels of `ticks`; `Count` keeps the
     dashboard's labels. Below 1 GiB the memory axis is on whole MiB, in decimal steps (500
     MiB, not 512). The end label of a core count has no unit (`5.6`), as the axis has none;
     a rate's is whole from 10 up (`95 MB/s`), and the tooltip has one decimal (`95.0 MB/s`).
   - `LineChart` also gains `separate`: the tooltip's total of two lines, which the Peers
     chart has, is left out where the lines are of different quantities (the CPU and Memory
     charts), and a lone line of such a chart is named in a legend, since it could be either
     (the whole computer's when the OS does not report the node's CPU); the other charts
     keep their legend from two lines up. Only a lone first series has its area washed, so
     "This node" is washed only while the computer's line is missing, and the computer's
     muted line alone never is: washed, it read as this node's CPU.
   - A gap is a point half way between the two samples with no value in any series, so the
     tooltip and the table show a dash there, the tooltip's total too: a total needs a
     reading of every line (`ChartData::total_at`), as the sum of what is there read "0
     bytes/s" at every gap in the I/O chart. A line's end dot and the end label sit on its
     last finite value.
   - The charts' times are the node's samples. The computer's figures beside each are its
     newest sample at or before it, within 15 s (`MachineHistory::at`), so the computer's
     line breaks where the node's does. A series with no value in the range is left out: CPU
     or I/O the system does not report, or a computer that is not read. The charts sit in
     the card between the tiles and the process table, three across from 1200 px and stacked
     under. Each chart's empty frame has its own text (`resource_chart_empty_text`): "CPU
     not available" when the newest sample has no CPU and the chart no computer line, "The
     system does not report disk I/O" ("I/O" on Windows) when it has neither I/O counter,
     as the tiles above say; otherwise "Measuring… every 5 s" (now `DashSeries::empty_text`,
     shared with the dashboard's charts). One text for the three, read from the
     Memory chart, left the Disk chart "Measuring…" for good under `?unreadable`.
   - `MachineHistory` keeps every sample whole for 4 h; a sample published again with the
     same time replaces the newest. `busy_cores(span, now)` is the mean of the samples'
     figures in the span. The card's footer now shows that average over the last minute.
   - `HealthInput` gains `resources: ResourceInput` in this phase, with the node's sample and
     history and the computer's sample and history, for the Copy summary lines. The node's
     line adds the commit charge on Windows and names the I/O as the card does (`Disk 35.0
     MB/s read, 95.0 MB/s written`). Without a live sample it is the card's line under the
     tiles (`idle_line`, with the node's pid and `root_name`): the last run's line once the
     node stopped, and "Not measured until zebrad's next run" while it runs on after a
     reader panic. The computer's line is the card's footer line, so it has the busy share,
     swap, commit and pressure; its free space comes with phase 5. The lines come from the
     card's helpers (the dashboard's `resources` module is crate-visible for that), so the
     summary cannot disagree with the card.
   - `?backfill` also puts the mock's zebrad in Running at once, with the run started 45
     minutes before the load (`Mock::start_at`); the launcher's "zebrad started" note and
     zebrad's startup lines are stamped then (`Mock::backfilled_at`), and the startup lines
     arrive in one batch, so This run, the Logs page and Uptime agree. Its statistics start
     at the load. The 40 minutes of samples reach each new listener before the live ones. With
     `?herd` the backfilled computer counts the main zebrad only.
5. **Free space and verdicts.**
   - `firstrun::volume`, and volumes in `MachineResources` every 60 s.
   - Rules 19–21, `DISK_RULES` and `MEMORY_RULES`, and `Action::OpenDataFolder`.
   - The sustain helpers (`available_below_for`, `pressure_at_least_for`,
     `commit_above_for`) and `Episode` in `machine_history.rs`.
   - The exit sentences, and the Disk tile's free space.
   - `?lowdisk`, `?lowmem` and `?nofit`, with values for each verdict: `?lowdisk=low`,
     `?lowmem=low`, `?lowmem=commit` and `?lowmem=restart`.

   Screenshots of each verdict. Ships: Zeal warns before the data disk or the memory runs
   out, and says so when a crash followed either.

   **Built.** As planned, with these differences:

   - `firstrun::Volume` is as designed. On Unix the label is the topmost of the folder and
     its ancestors on the folder's device, so a bind mount or a btrfs subvolume is a volume
     of its own; on Windows the key is the volume path in lower case, read from the folder
     with its links resolved, as its space is.
   - `MachineReader::volume` has a default, `firstrun::volume_within`, which the platform
     readers keep; tests script it. A `DataDir`'s path is the folder of the node's chain
     database, `<data folder>/state/state` (`state` in zebrad's `state.cache_dir`, where a
     legacy import also puts the old one), so a link or a mount that puts the chain on
     another disk at either level is the volume measured. Before the chain exists,
     `firstrun::volume_within` measures the nearest folder that does, up to the data folder
     (`DataDir::data_dir`), which exists from the node's add. A data folder that cannot be
     read, or a dangling link in it, is a failed read and no volume, not the volume of the
     folder above it.
   - The data folders come from `RegistryHandle::watch_data_dirs` in launcher-core, which
     follows the registry's summaries (a node added, removed or given another folder), not
     from a `data_dirs` mapping of the settings in src-tauri, as several nodes have their own
     folders; a registry test checks that it follows them.
   - Each folder's volume is read on a blocking task of its own, at most one read in flight
     per folder (a `JoinSet`, with the folder of each task's id), so a hung mount holds up
     only the folders on it; they keep their last reading and its time. A volume's
     `measured_at` is the newest reading among its folders. The newest volumes go into every
     sample, and each read that ends updates the sample already published, so the UI's
     history gets the sample again with the same time and replaces its newest. A folder whose
     volume cannot be read is left out, with one warning per sampler and debug lines after
     it. On a
     platform without a machine reader the sampler stops at its first reading, as before,
     and reads no volumes. `MachineResources::volume_of(node)` finds a node's volume, and Copy
     diagnostics has a line per volume under the computer.
   - `ResourceInput` also has the node's `info` (its id finds its volume, its name is in the
     reasons) and `carries_memory`: whether the node is `AppState::memory_carrier`, one
     `Memo` for the app, so every page agrees. The memo calls
     `memory_carrier(memory, previous)` with every node of both networks and its mean memory
     over the last minute (`ResourceHistory::memory_mean`, `None` without a run). The
     largest carries the verdict, and the carrier so far keeps it while it has a run unless
     another node uses 5 % more, at least 256 MiB (`CARRIER_MARGIN_SHARE`,
     `CARRIER_MARGIN_BYTES`). Choosing on each node's newest sample let two nodes on their
     own 5 s clocks, whose memory moves between samples, pass the verdict and the Memory
     tile's tone back and forth from one sample to the next; the memo's previous value is
     the hysteresis, with no new state elsewhere.
   - `Episode` has `since` (the first reading of the run that began it) and `until` (the
     newest reading), and `Episode::current(readings, enters, leaves, sustain, max_gap)` runs
     the rule over readings oldest first. Readings more than `max_gap` apart (the computer
     asleep, or not sampled) are not one run: an entering reading after a gap starts the run
     afresh, and an episode that holds across a gap is counted from the reading after it, so
     one low reading before a suspend and one after it are never the sustain time. Its loop is
     `EpisodeFold`, whose `step` takes one reading, so a fold can go on later. Rule 20's
     conditions are `MemoryCondition`s (`AvailableBelow`, `PressureAtLeast`, which ends below
     its level, and `CommitAbove`, each with its entry threshold, sustain time and leave
     threshold) and `MachineHistory::episode(condition)` gives the episode, with the charts'
     `GAP` (15 s). Rule 19's are `FreeBelow`s (under so many bytes, or a share of the volume
     where that is less, with a margin), on the readings of the volume a node's data is on
     now (`free_episode(node, condition)`, each reading against its own volume's size); they
     and rule 21 pass `VOLUME_GAP` (180 s, three of the volume sampler's 60 s intervals), as
     `VOLUME_INTERVAL` is in launcher-core. The app's history is
     `MachineHistory::following(memory, free)` with rules 19 and 20's conditions
     (`health::resources::machine_history`): each sample it lets go past `MAX_SAMPLES` goes
     into a fold per memory condition and, per node, a fold per free space condition, which
     the episode then goes on from, so an episode outlasts the samples kept (see "Past the
     4 h kept" under Rules). A node's folds start afresh when its volume's label changes,
     and go once none of them is in a run or an episode, as the readings kept then say all
     there is.
     `MachineHistory` also gains `latest`, `volume_readings(node)` (one per reading, though
     the samples carry each for 60 s; a reading of the same volume less than 60 s older than
     the one before is that reading again, as a shared volume falls back to another folder's
     read of the same round when a folder leaves the list or its read fails, and only one
     further back is a clock step, which the episodes take for a gap),
     `current_volume_readings(node)` (the newest run of them with one label, for rules 19
     and 21) and `any_between` for the exit sentences. The folds carried past the samples let
     go count a reading once by the same rule.
   - Rule 20 checks the computer sample's age, as designed. Rules 19 and 21, the Disk tile,
     the card's footer (and Copy summary's computer line) and the exit's disk sentence leave
     out a volume reading more than `VOLUME_GAP` (90 s) old (`volume_fresh`), since a folder
     whose read hangs keeps its last reading in every sample. Rule 19's warning reads "12.0 GB free of 1,000.0 GB on
     the disk with this node's data (/mnt/zcash) for 3 min. zebrad stops when a write
     fails."; rule 20's on macOS "macOS reports critical memory pressure for 1 min; Zebra ·
     Mainnet uses 6.1 GiB of it", and on Windows "Windows has committed 23 of 24 GiB (96 %)
     for 3 min; Zebra · Mainnet commits 7 GiB of it". The thresholds are named constants in
     `ui/src/health/resources.rs`.
   - Rule 21 takes the state's size at each volume reading from the metrics history, and the
     newest where the history has none; it needs this run's gauge.
   - The exit has no field for its signal. The supervisor's detail names it ("killed by
     signal 9") when zebrad logged no reason, so the memory sentence needs an exit without
     a code whose detail is that or none. The commit sentence counts for any crash, not only
     a kill. Every sentence needs an unrequested exit classed `Crash` (an unrequested
     `SIGKILL` is one): rule 2's other failures (a port in use, a configuration error, a
     locked database, a failed spawn, the end of support) have causes of their own. The sentences are parts of the reason, as its other parts are, so they start in
     lower case: "the computer was almost out of memory just before; the system may have
     stopped it", "only 1.2 GB was free on its disk".
   - The memory verdict goes only on its carrier. Until the overview's
     `MachineStrip` (phase 6), the other nodes show nothing about it, on either tab.
   - The Disk tile takes the warning tone from `DISK_RULES` while the node runs, and adds the
     free space also while it waits for zebrad's metrics. The card's footer, and with it Copy
     summary's computer line, ends with "212.4 GB free on the data disk".
   - The mock's volumes: `/` (212.4 GB free of 1,000.2 GB), `/mnt/storage` (1,834.5 of
     4,000.8 GB), `/mnt/zcash` (3,412.7 of 8,001.6 GB) and, for any other folder, its first two
     parts (120 of 500.1 GB). `?nofit` shows after a minute, at once with `&backfill`.
     `?lowmem` makes macOS's pressure critical and Windows' commit charge 96 % of its limit,
     and with `?crashloop` the system kills zebrad with signal 9 on Linux and macOS, so the
     exit's memory sentence shows; `?lowdisk&crashloop` shows the disk's. With `?lowmem` on
     Windows the available memory gives the reason, so `?lowmem=commit` (which implies
     `?os=windows`) leaves the memory as usual and only the commit charge high. `?lowdisk=low`
     (12 GB) and `?lowmem=low` (8 %) give the Attention forms, and `?lowmem=restart` runs on
     an 8 GiB computer (`SMALL_COMPUTER`), where the syncing zebrad's 6 GiB or more offer
     Restart.
6. **Overview.**
   - `MachineStrip` with its volume lines.
   - The card lines and sparklines.
   - `ResourcesTable` with "Other programs".
   - The `?herd` data.
   - `?tree`: a Zebend · Mainnet node in `mock::herd` and `on_extra_node_resources` in
     `subscribe_extra`, with a screenshot of the Zebend node's page.

   It ships in the mock at once; real users see it when MULTI-NODE phase 2 brings several
   nodes.
7. **Several nodes and wrapper trees** (with MULTI-NODE phases 2 and 4).
   - One sampler per `NodeRuntime`, and the node-scoped events and commands.
   - `NodeSummary`'s resource fields for the tray.
   - The machine sampler fed the registry's folders.
   - Generic and Zebend trees; the parent links and sticky members already cover
     `start_new_session`.
   - `dir_size` for kinds without a size metric.
   - Leftover processes reported after the root exits.

   **Built so far**, with MULTI-NODE phase 2a's registry, which runs zebrad nodes only:

   - `runtime::spawn` starts a `ResourceSampler` beside each node's supervisor, RPC monitor
     and metrics poller, on that supervisor's probe watch; `NodeHandle.resources` carries its
     receiver, and the sampler ends with the node's supervisor. `RegistryConfig` gains
     `resource_interval` (5 s) for the tests. The sampler is started in the node's tracing
     span and its task runs in the span current at its spawn, so what it logs goes to that
     node's log, not to every node's. M3 replaced these samplers with one
     [ResourceHub](#the-resourcehub), which names each line's node from its spec watch, so a
     rename by the first run no longer leaves the lines under the old id (bugs-deferred row 21).
   - `node_resources` carries a `NodeEvent { node, value }`, like every other node event
     (MULTI-NODE.md, "Built differently"), not the `NodeResourcesEvent { node, resources }`
     of [Types](#types), which is not added. `get_node_resources` takes the node's id;
     `machine_resources` and `get_machine_resources` are unchanged. The bridge starts and
     stops a node's resource forwarder with its other forwarders. M3 replaced the
     `node_resources` and `machine_resources` events with the `tick` event, every 5 s with
     what changed, so the bridge has no resource forwarder any more, and the M3
     simplification dropped the snapshot commands, which a full tick replaces.
   - The app keeps one `MachineSampler`, and `AppState` only its receiver: each node's
     samples are in the registry. Since phase 5 it is fed the registry's data folders.
   - Copy diagnostics gives each node's newest sample, with one line per process, in a
     "resources" section of that node's part, after its statistics, and the computer's in a
     "Computer" section after the nodes' parts (`diagnostics::machine_section`), instead of
     one `resources_section(node, machine)`.
   - The UI: every `NodeState` keeps its own `resources` and `resource_history` from the
     node-scoped event and snapshot (a snapshot older than an event is dropped, as for the
     other node events), so the Resources card shows the selected node's tree. The card's
     footer still shows the computer on every node's card, as the overview's `MachineStrip`
     (phase 6) is not built.
   - The mock: every node of `?herd`, and every node the add-node dialog adds, has samples of
     its own with the `?herd` figures of [Mock data](#mock-data-uisrcmockresourcesrs), and
     `?herd`'s computer has 16 CPUs and 32 GiB. A zebrad the dialog adds, for which the
     design gives no figures, uses what the main zebrad uses at the tip. The herd's nodes come
     through the mock's node-scoped API, as the real backend's do, so `subscribe_extra` and
     `on_extra_node_resources` are not needed: phase 2a removed `subscribe_extra`.
   - A registry test runs two nodes on fake zebrads, one of them holding 128 MiB, and checks
     that each node's samples name its own zebrad and only that node's show the memory
     (Linux, like the other live tests).
   - Not built yet: `NodeSummary`'s `cpu_cores` and `memory_bytes` (the tray shows no figures
     per node before its per-node submenus, MULTI-NODE phase 2b), Generic and Zebend trees
     (MULTI-NODE phase 4), `dir_size`, and leftover processes after the root exits.

Through every phase:

- this document is kept current;
- ARCHITECTURE.md gains rows in "Process control per OS" and "Status and metrics";
- `ui/README.md` and the mock's flag table list the new flags.

## Open questions

1. **Disk history.** Answered: Zeal keeps a row every 10 minutes for 2 years
   ([History on disk](#history-on-disk)), with each node's state size in it. The "disk
   fills in N days" projection is still to be designed.
2. **Zeal's own use.** Answered: Zeal gets a row of its own, which the hub measures
   ([Zeal's own row](#zeals-own-row)); the UI does not show it yet.
3. **Exit classes.** Add `ExitClass::DiskFull` (from "No space left on device" or "There is
   not enough space on the disk") and `ExitClass::OutOfMemory` (from "memory allocation of
   N bytes failed")? Should a full disk stop the restarts? This design adds only reason
   sentences.
4. **Expected sizes.** Who keeps the expected chain size per kind and network that rule 21
   needs? Today there is only Mainnet zebrad's 300 GB (`LOW_SPACE_BYTES`).
5. **Windows threads.** Is a thread count worth a Toolhelp snapshot every 30 s while the
   process table is open?
6. **Escaped members.** Should the stop escalation also kill sticky Unix members outside
   the group (MULTI-NODE phase 4), using `pidfd_send_signal` on Linux against pid reuse?
   This design only reports them.
7. **Memory labels.** GiB, as proposed, or binary figures labelled "GB", as Activity
   Monitor and Task Manager print them?
8. **Linux PSI.** Where it is enabled, is `/proc/pressure/memory` a better memory signal
   than MemAvailable?
9. **Shared disks.** MULTI-NODE.md (Data and disk) has the overview sum the expected sizes
   of the nodes on one disk against its free space. Rule 21 checks each node alone, so two
   Mainnet zebrads on one disk can each pass while together they do not fit. Should rule 21
   count the shared free space once, or is the sum left to MULTI-NODE?

Unconfirmed, to be checked in the phase named:

- **Phase 3** (built; still unchecked, see phase 3):
  - libproc calls in a notarized, hardened-runtime build. No hardened-runtime entitlement
    concerns process information, and Zeal is not sandboxed, so they are expected to work.
  - The Mach timebase a Rosetta-translated process sees, and whether `hw.tbfrequency` gives
    the native rate instead; also the page size `host_page_size` gives there.
  - The macOS available-memory formula, against Activity Monitor.
  - How much network traffic the Windows job's I/O counters include.
  - Whether `QueryInformationJobObject` fails with `ERROR_MORE_DATA` on a short process
    list (the loop handles both cases).
  - Whether a console host (`conhost.exe`) shares zebrad's job on Windows.
- **Phase 2:** the cost of the `/proc` scan with thousands of processes. Measured: 11 ms
  for 2,600 processes on one computer (see phase 2); the per-tick debug log shows it
  elsewhere.
- **MULTI-NODE phases 3–5:** whether Zakura, Zaino, Zallet and the zcashd build start
  children or export process metrics of their own.
- **Estimates:** the 16,000-SST estimate. (A Rust `/proc` scan of a few hundred processes
  takes under 5 ms: 0.6 ms for 150.)

## Alternatives considered

Two ways to measure were weighed:

- **Own readers:** Zeal's own per-OS readers and the job's accounting, which this design uses.
- **sysinfo:** sysinfo 0.40.1 with its default features off, behind a trait.

This design keeps the own readers' measurement and the restraint in the UI that the sysinfo
approach argued for. The comparison follows eight questions.

### OS API claims

**The own readers** are right where checked:

- job totals include terminated processes, and the process list must be grown and retried
  ([sdk-api][jobobject-list]);
- `PROCESS_QUERY_LIMITED_INFORMATION` is enough for `GetProcessMemoryInfo`
  ([sdk-api][getprocessmemoryinfo]);
- libproc's list calls return counts of pids;
- XNU's times are Mach ticks;
- Linux folds reaped children's CPU and I/O into the parent;
- its correction of the research's rate rule (the worked example above).

Their first version had two errors and one race, which this design corrects:

- It skips job members whose `GetProcessTimes` exit time is set. Microsoft: "If the process
  has not exited, the content of this structure is undefined." This design waits on the
  handle instead.
- It reads commit from `GlobalMemoryStatusEx`, whose `ullTotalPageFile` is "the current
  committed memory limit for the system or the current process, whichever is smaller"
  ([sdk-api][memorystatusex]). This design uses `K32GetPerformanceInfo`, which is
  system-wide ([sdk-api][performance-information]) and drops one windows-sys feature.
- Its fold counts twice when a reap lands between the reads of a parent and its child: the
  child goes to `lost` and then reappears in the parent's rollup. This design waits one
  tick before moving a departed child to `lost`.

**sysinfo** is described here as its 0.40.1 source behaves. `winapi` 0.3.9 is already in
`Cargo.lock`, through dlopen2, libloading and gio-sys, so sysinfo would add only itself,
ntapi on Windows and objc2-io-kit on macOS. What it gives up is more than it seems, though:

- CPU of short-lived children and of orphans is lost. Short-lived children are the pattern
  of Zebend's supervisor.
- macOS memory is RSS (`pti_resident_size`), and there are no OS peaks. RSS leaves out
  compressed pages, so it reads below Activity Monitor exactly under memory pressure.
- Without the job, Windows trees come from Toolhelp parent pids, which can be stale. Only
  start times in whole seconds guard them.

### The no-mutex rule

Both comply:

- an actor owns its state and publishes through `watch`;
- inputs move into `spawn_blocking` and back, so nothing is shared;
- the own readers' `Arc<Job>` and `Weak<Job>` count references and take no lock.

One actor for all nodes would need a registration protocol; one sampler per node needs
none.

### Dependencies and licences

- **Own readers:** adds two cargo features and no crate.
- **sysinfo:** adds sysinfo (MIT), plus ntapi 0.4.3 (Apache-2.0 OR MIT) on Windows and
  objc2-io-kit 0.3.2 (Zlib OR Apache-2.0 OR MIT) on macOS.
  - All of these are on deny.toml's list.
  - `[graph] all-features = true` turns on the features of workspace members only, so
    cargo-deny also sees sysinfo with its defaults off.
  - Its cost is churn, not licences: three breaking releases in 2026 (0.38, 0.39 and
    0.40, with the MSRV going from 1.88 to 1.95 in 0.39), and soundness fixes in 0.39.0,
    0.39.4 and 0.40.0.

### Cost on a syncing node

Both are negligible beside zebrad's five or more busy cores.

- **Own readers:** reads a few in-memory proc files or makes a few calls per member. It never
  reads `smaps`, which takes a busy process's memory-map lock, and never walks a running
  zebrad's data folder.
- **sysinfo:** enumerates every process on each refresh on macOS and Windows, even when it
  measures only the root: on Windows a full `CreateToolhelp32Snapshot`
  (`windows/system.rs:235-237`). Finding descendants needs `ProcessesToUpdate::All`, which
  on Windows opens a handle with `PROCESS_QUERY_INFORMATION | PROCESS_VM_READ` to every
  process (`windows/process.rs:73`). Endpoint-security tools may flag that pattern
  (unconfirmed).

### PID reuse and short-lived children

- **Own readers:**
  - identities with fine start times: 10 ms on Linux, 1 µs on macOS, 100 ns on Windows;
  - `IsProcessInJob`;
  - POSIX's rule that a group id is not reused while the group lives;
  - kernel rollups, and exact totals on Windows.
- **sysinfo:** start times in whole seconds and no rollups. A child that starts and exits
  between two samples is lost, and so is a descendant whose parent has died.

### Windows job semantics

- **Own readers:** uses the job for both the boundary and the totals. It holds the job only
  through a `Weak`, for one read at a time, and dropping the run's handle terminates a
  kill-on-close job, so `KILL_ON_JOB_CLOSE` timing does not change; a duplicated handle
  would delay it by a tick.
- **sysinfo:** leaves the job unused. Its own fallback for Windows needs the job handle, and
  that is the supervisor change it set out to avoid.

### macOS hardened runtime

The same for both:

- Zeal is signed with a Developer ID, uses the hardened runtime and is not sandboxed.
- No hardened-runtime entitlement concerns process information.
- XNU first runs a MAC hook (`mac_proc_check_proc_info`), which is where the App Sandbox
  would step in. It then requires the same uid, unless the caller holds
  `PRIV_GLOBAL_PROC_INFO`.

This is unconfirmed by test, so phase 3 checks a notarized build. The Rosetta timebase
question also applies to both.

### Noise in the UI

- **The own readers' first rules were too loud for several nodes.**
  - "Busy at the tip" would fire on a zebrad that serves Zaino, Zallet or a rescan.
  - Its 10-minute sustain on the low-disk warning is long for a node that writes as fast
    as it syncs.
- **The sysinfo approach's two rules are the right scope**, but they have no leave margin,
  so its 20 GB warning would flap during compaction.
- **This design** keeps that scope, the own readers' leave margins and their "chain may not
  fit".
- **Charts.** A `Unit` enum gives readable whole-GiB ticks; pre-scaled values with a unit
  string do not.
- **Both** keep tables in tree order and show last-run values, not zeros, for a stopped
  node.

### What this design takes from each

- **From A:**
  - the per-OS readers, the job's accounting, the kernel rollups and the fold;
  - identities and sticky members;
  - the probe with a `Weak<Job>`, and measuring from the spawn to `finalize`;
  - volumes in the machine sample;
  - the local Mach declarations;
  - leave margins;
  - the mock backfill, and most of the tests.
- **From B:**
  - the reader trait, which keeps a sysinfo reader possible;
  - two disk and memory rules and no CPU verdict;
  - the Restart condition (the node uses half the memory);
  - the chart `Unit` enum;
  - per-process I/O;
  - `?os=`;
  - I/O tests on a real disk, and the real-zebrad memory check;
  - the per-tick timing log.
- **New here:**
  - one sampler per node;
  - the Windows liveness and commit fixes, and the torn-read grace;
  - no busy-at-the-tip rule;
  - no disk projection until history outlives 4 h.

## Sources

Zeal, branch `main` at 02482f7 (after #88, the network tabs): the paths cited above, with
[MULTI-NODE.md](MULTI-NODE.md) for the node kinds and the registry.

**Operating systems:**

- **Microsoft:**
  - [GetProcessTimes][getprocesstimes]
  - [GetProcessMemoryInfo][getprocessmemoryinfo]
  - [JOBOBJECT_BASIC_PROCESS_ID_LIST][jobobject-list]
  - [JOBOBJECT_BASIC_ACCOUNTING_INFORMATION][jobobject-accounting]
  - [PERFORMANCE_INFORMATION][performance-information]
  - [MEMORYSTATUSEX][memorystatusex]
  - [Nested jobs][nested-jobs]
  - [IO_COUNTERS](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-io_counters)
    and the scope of the I/O counters, "file, network, and device"
    ([WMI, archived](https://learn.microsoft.com/en-us/previous-versions/aa394323(v=vs.85)))
  - Raymond Chen on [pid reuse][chen-reuse] and [stale parent pids][chen-ppid]
- **POSIX:** [Process ID Reuse][posix-reuse].
- **Linux man pages:**
  - [proc_pid_stat(5)](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html)
  - [proc_pid_status(5)](https://man7.org/linux/man-pages/man5/proc_pid_status.5.html)
  - [proc_pid_statm(5)](https://man7.org/linux/man-pages/man5/proc_pid_statm.5.html)
  - [proc_pid_io(5)](https://man7.org/linux/man-pages/man5/proc_pid_io.5.html)
  - [proc_tid_children(5)](https://man7.org/linux/man-pages/man5/proc_tid_children.5.html)
- **Linux source:** `fs/proc/base.c`, `fs/proc/array.c` and `kernel/exit.c`.
- **XNU source** ([apple-oss-distributions/xnu](https://github.com/apple-oss-distributions/xnu)):
  - `bsd/kern/proc_info.c`
  - `bsd/kern/kern_exit.c`
  - `bsd/kern/kern_resource.c`
  - `bsd/kern/kern_memorystatus_notify.c`
  - `libsyscall/wrappers/libproc/libproc.c`
- **Apple:** [Hardened Runtime](https://developer.apple.com/documentation/security/hardened-runtime).

**Crates, as locked:**

- libc 0.2.191 (`src/unix/bsd/apple/mod.rs`);
- nix 0.31.3 (`src/unistd.rs`, `Cargo.toml`);
- windows-sys 0.61.2 (`System/{JobObjects,ProcessStatus,Threading}`);
- sysinfo 0.40.1 (`src/windows/{system,process}.rs`).

**Zebra:**

- [requirements](https://zebra.zfnd.org/user/requirements.html);
- issues [#9699](https://github.com/ZcashFoundation/zebra/issues/9699),
  [#11090](https://github.com/ZcashFoundation/zebra/issues/11090) and
  [#1634](https://github.com/ZcashFoundation/zebra/issues/1634);
- `zebra-state` at the pinned commit e8db87eb, for the RocksDB gauges.

**Monitoring practice:** node-exporter's alert rules
([node-mixin](https://github.com/prometheus/node_exporter/blob/master/docs/node-mixin/alerts/alerts.libsonnet)).

[getprocesstimes]: https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getprocesstimes
[getprocessmemoryinfo]: https://learn.microsoft.com/en-us/windows/win32/api/psapi/nf-psapi-getprocessmemoryinfo
[jobobject-list]: https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_process_id_list
[jobobject-accounting]: https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_accounting_information
[performance-information]: https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-performance_information
[memorystatusex]: https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/ns-sysinfoapi-memorystatusex
[nested-jobs]: https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs
[chen-reuse]: https://devblogs.microsoft.com/oldnewthing/20110107-00/?p=11803
[chen-ppid]: https://devblogs.microsoft.com/oldnewthing/20150403-00/?p=44313
[posix-reuse]: https://pubs.opengroup.org/onlinepubs/9799919799/basedefs/V1_chap04.html
