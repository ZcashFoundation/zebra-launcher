//! Spawning zebrad and stopping it, and the OS process primitives behind the
//! pid file ([`is_alive`], [`terminate_pid`], [`executable_of`]).
//!
//! Spawning happens on one long-lived thread, the [`Spawner`]: on Linux the
//! child's parent-death signal is tied to the thread that forked it, and on
//! Windows the child is created suspended, put in its own job object, and
//! resumed, which is simplest done synchronously. The registry starts one
//! spawner for all its nodes, so every node's parent-death signal follows the
//! same thread, which lives as long as the registry. A spawn that does not
//! return, such as one of a program on a share that stopped answering, holds up
//! no other: after [`SPAWN_STALL`] the spawner starts another thread, which lives
//! as long. The supervisor keeps a
//! [`ChildHandle`] to stop the process and moves the `Child` itself into a
//! task that waits for it.
//!
//! All raw OS calls live in the two backends, `unix` and `windows`, which
//! offer the same functions so they can be read side by side.

#[cfg(windows)]
use std::sync::Weak;
use std::{
    collections::VecDeque,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use tokio::{
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    runtime::Handle,
    sync::{mpsc, oneshot},
};

use crate::impls::{self, Impl, ZEBRAD};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
pub(crate) mod windows;

/// Returns true when a process with `pid` exists: on Unix also when it
/// belongs to another user, on Windows only until it has ended (its process
/// object is signaled, once its handles are closed).
///
/// For a process the launcher did not start; the pid file's check adds the
/// rules about pid 0 and the launcher's own pid.
pub(crate) fn is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unix::is_alive(pid)
    }
    #[cfg(windows)]
    {
        windows::is_alive(pid)
    }
}

/// Whether this user's launcher has permission to signal `pid`: false on Unix when `kill(pid, 0)`
/// fails with `EPERM`, ruling out processes owned by root or another user.
pub(crate) fn can_signal(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unix::can_signal(pid)
    }
    #[cfg(windows)]
    {
        let _ = pid;
        true
    }
}

/// Sends the platform's termination request to a process the launcher did
/// not start: `SIGTERM` on Unix, `TerminateProcess` on Windows (a stale
/// process is in no job the launcher owns).
pub(crate) fn terminate_pid(pid: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::terminate(pid)
    }
    #[cfg(windows)]
    {
        windows::terminate_pid(pid)
    }
}

/// How many running zebrads [`launched_here`] knows at once: far more than a
/// launcher runs, with room for the tests, which run many supervisors in one
/// process. Beyond it a zebrad is not known, as before the table existed.
const MAX_LAUNCHED: usize = 256;

/// The pids of the zebrads this process spawned whose runs have not ended, a
/// slot each; 0 marks a free slot. Atomics rather than a lock: a spawn takes
/// a free slot ([`Launched::register`]), the end of its run frees it.
static LAUNCHED: [AtomicU32; MAX_LAUNCHED] = [const { AtomicU32::new(0) }; MAX_LAUNCHED];

/// Holds a zebrad's slot in [`LAUNCHED`] from its spawn until its
/// [`ChildHandle`] is dropped, which the supervisor does once the run has
/// ended (zebrad exited).
#[derive(Debug)]
struct Launched(Option<&'static AtomicU32>);

impl Launched {
    fn register(pid: u32) -> Self {
        // 0 marks a free slot, and no child has it.
        let slot = (pid != 0)
            .then(|| {
                LAUNCHED.iter().find(|slot| {
                    slot.compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                })
            })
            .flatten();
        if slot.is_none() {
            tracing::warn!(pid, "too many zebrads running to tell them from leftovers");
        }
        Self(slot)
    }
}

impl Drop for Launched {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            slot.store(0, Ordering::Release);
        }
    }
}

/// Whether `pid` is a zebrad this launcher spawned and whose run has not
/// ended: never one an earlier launcher run left behind, although it can run
/// the same binary (nodes on one channel share it) and have a pid the earlier
/// run recorded.
pub(crate) fn launched_here(pid: u32) -> bool {
    pid != 0
        && LAUNCHED
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == pid)
}

/// Whether [`executable_of`] can read the executable of every zebrad the
/// launcher starts, so a live process whose executable it cannot read is not
/// one of them. True on Linux: `/proc/<pid>/exe` of a process of the same
/// user can be read unless the process made itself undumpable, and zebrad
/// does not; another user's process and a kernel thread cannot be read.
pub(crate) const READS_EVERY_ZEBRAD_EXECUTABLE: bool = cfg!(target_os = "linux");

/// The executable of the running process `pid`, if the platform tells us: it
/// reads `/proc/<pid>/exe` on Linux, calls `proc_pidpath` on macOS and
/// `QueryFullProcessImageNameW` on Windows. `None` on other platforms, or
/// when the executable cannot be read (for example a process owned by
/// another user).
pub(crate) fn executable_of(pid: u32) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        unix::executable_of(pid)
    }
    #[cfg(windows)]
    {
        windows::executable_of(pid)
    }
}

/// The argument that asks zebrad to shut down when its stdin closes.
///
/// Proposed upstream; fake-zebrad implements it already.
pub const SHUTDOWN_ON_STDIN_CLOSE_ARG: &str = "--shutdown-on-stdin-close";

/// How to run zebrad.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZebradCommand {
    /// The zebrad binary.
    pub binary: PathBuf,
    /// The config file passed with `-c`.
    pub config: PathBuf,
    /// Extra arguments after `start`.
    pub extra_args: Vec<OsString>,
    /// Extra environment variables, set after the implementation's own. Inherited `ZEBRA_*`,
    /// `ZAKURA_*` and `ZEAL_*` variables are removed first ([`impls::SCRUB_ENV`]), so the
    /// launcher's config is not silently overridden.
    pub env: Vec<(OsString, OsString)>,
    /// The implementation it runs: its environment, and how its lines are read.
    pub imp: &'static Impl,
    /// Pass [`SHUTDOWN_ON_STDIN_CLOSE_ARG`] and keep a pipe to zebrad's stdin,
    /// so dropping the pipe is a graceful stop on every platform, also when
    /// the launcher dies. Needs a zebrad that understands the flag.
    pub shutdown_on_stdin_close: bool,
    /// Windows only: kill zebrad when the launcher exits for any reason,
    /// including a crash (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
    ///
    /// Paired with [`Self::shutdown_on_stdin_close`]: while that is off this
    /// stays on, or a launcher crash would leave zebrad running with nothing
    /// to stop it; once the bundled zebrad has the flag the closing pipe does
    /// the job gracefully and this can be turned off. Nothing turns it off
    /// yet. [`Spawner::spawn`] asserts the pairing in debug builds.
    pub kill_on_launcher_exit: bool,
}

impl ZebradCommand {
    /// `binary -c config start` as zebrad, with the stdin-close mode off and the Windows
    /// kill-on-exit job limit on.
    pub fn new(binary: impl Into<PathBuf>, config: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            config: config.into(),
            extra_args: Vec::new(),
            env: Vec::new(),
            imp: &ZEBRAD,
            shutdown_on_stdin_close: false,
            kill_on_launcher_exit: true,
        }
    }

    /// Whether zebrad still stops when the launcher dies: its stdin pipe
    /// closes, or (Windows) its job is closed.
    fn stops_when_launcher_dies(&self) -> bool {
        self.shutdown_on_stdin_close || self.kill_on_launcher_exit
    }

    /// Whether a requested stop lets zebrad run its shutdown: the stdin
    /// pipe closes ([`Self::shutdown_on_stdin_close`]), or `SIGTERM` is sent
    /// on Unix. Without the stdin mode a stop on Windows terminates the
    /// process instead ([`StopMethod::Terminated`]); `Status::stop_is_graceful`
    /// tells the UI.
    pub fn stop_is_graceful(&self) -> bool {
        self.shutdown_on_stdin_close || cfg!(unix)
    }
}

/// A freshly spawned zebrad, split into the parts the supervisor needs.
pub struct SpawnedChild {
    /// Stops the process.
    pub handle: ChildHandle,
    /// Waits for the process. Killed on drop as a last resort.
    pub child: Child,
    /// zebrad's stdout.
    pub stdout: ChildStdout,
    /// zebrad's stderr.
    pub stderr: ChildStderr,
    /// `/proc/<pid>/exe` opened synchronously at spawn before `child` can be reaped.
    #[cfg(target_os = "linux")]
    pub exe: Option<std::fs::File>,
}

/// How a stop was requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopMethod {
    /// The stdin pipe was closed; zebrad shuts down gracefully.
    StdinClosed,
    /// `SIGTERM` was sent; zebrad shuts down gracefully.
    Signal,
    /// The process was terminated outright (Windows without the stdin mode).
    Terminated,
}

/// What a sampler needs to find a run's process tree. The supervisor publishes it from the
/// spawn until the run is finalized (`SupervisorHandle::watch_probe`).
#[derive(Clone, Debug)]
pub struct TreeProbe {
    /// The supervisor's run id.
    pub run: u64,
    /// The process Zeal started; on Unix also its process group id.
    pub pid: u32,
    /// When the supervisor saw the spawn, checked against the root's start time at the run's
    /// first reading.
    pub spawned_at: SystemTime,
    /// The same moment on the monotonic clock: the base of every rate.
    pub spawned: Instant,
    /// The run's job, upgraded only for the length of one read. The run's [`ChildHandle`]
    /// holds the only stored strong reference. A read in flight keeps the job open to its end,
    /// so dropping the handle kills the job's processes itself (`KILL_ON_JOB_CLOSE`).
    #[cfg(windows)]
    pub(crate) job: Weak<windows::Job>,
}

/// What the supervisor keeps to stop zebrad.
#[derive(Debug)]
pub struct ChildHandle {
    pid: u32,
    /// Marks `pid` as this launcher's ([`launched_here`]) while the handle lives.
    _launched: Launched,
    stdin: Option<ChildStdin>,
    /// The only stored strong reference to the job: a read holds another while it runs.
    #[cfg(windows)]
    job: Arc<windows::Job>,
}

/// A job that kills on close ends with the handle, not with the last reference to it: a
/// sampler's read in flight holds the job open until the read ends.
#[cfg(windows)]
impl Drop for ChildHandle {
    fn drop(&mut self) {
        if self.job.kills_on_close() {
            // Nothing is left to report to: a job that cannot be terminated still kills its
            // processes when the read's reference is dropped.
            let _ = self.job.terminate();
        }
    }
}

impl ChildHandle {
    /// The process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The probe of this child's tree for run `run`, spawned at `spawned_at` (`spawned` on the
    /// monotonic clock). The only place a probe is made.
    pub fn probe(&self, run: u64, spawned_at: SystemTime, spawned: Instant) -> TreeProbe {
        TreeProbe {
            run,
            pid: self.pid,
            spawned_at,
            spawned,
            #[cfg(windows)]
            job: Arc::downgrade(&self.job),
        }
    }

    /// Asks zebrad to stop, as gracefully as the platform and the zebrad allow.
    pub fn request_stop(&mut self) -> io::Result<StopMethod> {
        if let Some(stdin) = self.stdin.take() {
            drop(stdin);
            return Ok(StopMethod::StdinClosed);
        }
        #[cfg(unix)]
        {
            unix::terminate(self.pid)?;
            Ok(StopMethod::Signal)
        }
        #[cfg(windows)]
        {
            self.kill()?;
            Ok(StopMethod::Terminated)
        }
    }

    /// Kills zebrad and, where the platform allows, everything it started.
    pub fn kill(&mut self) -> io::Result<()> {
        self.stdin.take();
        #[cfg(unix)]
        {
            unix::kill_group(self.pid)
        }
        #[cfg(windows)]
        {
            self.job.terminate()
        }
    }
}

/// How long a spawn may hold every spawner thread before a request waiting behind it gets a
/// thread of its own. A spawn takes milliseconds, but opening a program on a drive or network
/// share that stopped answering blocks in the kernel for minutes, and one node's program must
/// not hold up every other node's start.
pub const SPAWN_STALL: Duration = Duration::from_secs(2);

struct SpawnRequest {
    command: ZebradCommand,
    reply: oneshot::Sender<io::Result<SpawnedChild>>,
}

/// Spawns zebrad processes from one dedicated thread, which ends when the last clone is
/// dropped. The registry starts one and gives it to every node's supervisor, so the
/// parent-death signal of every node follows that thread, which lives as long as the
/// registry. Each request waits for a thread that is not spawning: once every thread has been
/// spawning for [`SPAWN_STALL`] (a program on a share that stopped answering), the spawner
/// starts another thread, which lives as long.
#[derive(Clone, Debug)]
pub struct Spawner {
    tx: mpsc::UnboundedSender<SpawnRequest>,
    /// How many processes the threads spawned.
    spawned: Arc<AtomicU64>,
}

impl std::fmt::Debug for SpawnRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnRequest")
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

impl Spawner {
    /// Starts the first spawner thread, and the task that hands it the requests. `runtime` is
    /// the runtime the task runs on and the children's pipes and exit notifications are
    /// registered with.
    pub fn new(runtime: Handle) -> io::Result<Self> {
        let (tx, requests) = mpsc::unbounded_channel();
        let (done, finished) = mpsc::unbounded_channel();
        let spawned = Arc::new(AtomicU64::new(0));
        let start = {
            let (runtime, spawned) = (runtime.clone(), Arc::clone(&spawned));
            move |index| spawn_thread(runtime.clone(), index, done.clone(), Arc::clone(&spawned))
        };
        let first = start(0)?;
        runtime.spawn(dispatch(requests, finished, first, start));
        Ok(Self { tx, spawned })
    }

    /// How many processes this spawner's threads have spawned, for every supervisor it serves.
    pub fn spawned(&self) -> u64 {
        self.spawned.load(Ordering::Relaxed)
    }

    /// Spawns `command` and returns its parts.
    pub async fn spawn(&self, command: ZebradCommand) -> io::Result<SpawnedChild> {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(SpawnRequest { command, reply })
            .map_err(|_| io::Error::other("the zebrad spawner thread has exited"))?;
        response
            .await
            .map_err(|_| io::Error::other("the zebrad spawner thread dropped the request"))?
    }
}

/// Starts spawner thread `index`, which spawns the requests sent to it one at a time and sends
/// `done` its index after each. It ends when its sender is dropped.
fn spawn_thread(
    runtime: Handle,
    index: usize,
    done: mpsc::UnboundedSender<usize>,
    spawned: Arc<AtomicU64>,
) -> io::Result<std::sync::mpsc::Sender<SpawnRequest>> {
    let (tx, rx) = std::sync::mpsc::channel::<SpawnRequest>();
    std::thread::Builder::new()
        .name("zebrad-spawner".into())
        .spawn(move || {
            let _guard = runtime.enter();
            while let Ok(request) = rx.recv() {
                let result = spawn_here(&request.command);
                if result.is_ok() {
                    // Counted before the reply, which orders it before what the caller
                    // reads next.
                    spawned.fetch_add(1, Ordering::Relaxed);
                }
                let _ = request.reply.send(result);
                let _ = done.send(index);
            }
        })?;
    Ok(tx)
}

/// A spawner thread: where its requests go, and since when it has been spawning one.
struct SpawnThread {
    tx: std::sync::mpsc::Sender<SpawnRequest>,
    busy_since: Option<tokio::time::Instant>,
}

/// The [`Spawner`]'s task. It hands each request to a thread that is not spawning, one at a
/// time, so no request waits in a thread behind a spawn that does not return. While requests
/// wait and every thread has been spawning for [`SPAWN_STALL`], it starts one more with
/// `start`. It ends when the last `Spawner` is dropped, and its threads with it.
async fn dispatch(
    mut requests: mpsc::UnboundedReceiver<SpawnRequest>,
    mut done: mpsc::UnboundedReceiver<usize>,
    first: std::sync::mpsc::Sender<SpawnRequest>,
    start: impl Fn(usize) -> io::Result<std::sync::mpsc::Sender<SpawnRequest>>,
) {
    let mut threads = vec![SpawnThread {
        tx: first,
        busy_since: None,
    }];
    let mut waiting = VecDeque::new();
    loop {
        while !waiting.is_empty()
            && let Some(thread) = threads.iter_mut().find(|t| t.busy_since.is_none())
        {
            let request = waiting
                .pop_front()
                .expect("the loop runs while a request waits");
            match thread.tx.send(request) {
                Ok(()) => thread.busy_since = Some(tokio::time::Instant::now()),
                // Not expected: an idle thread waits for its next request, and one whose spawn
                // panicked never sent `done`, so it stays busy.
                Err(std::sync::mpsc::SendError(request)) => {
                    let ended = io::Error::other("the zebrad spawner thread has exited");
                    let _ = request.reply.send(Err(ended));
                }
            }
        }
        // Every thread is spawning: all of them have stalled once the latest has.
        let stalled = threads
            .iter()
            .filter_map(|thread| thread.busy_since)
            .max()
            .map_or_else(tokio::time::Instant::now, |since| since + SPAWN_STALL);
        tokio::select! {
            request = requests.recv() => match request {
                Some(request) => waiting.push_back(request),
                None => return,
            },
            Some(index) = done.recv() => threads[index].busy_since = None,
            () = tokio::time::sleep_until(stalled), if !waiting.is_empty() => {
                match start(threads.len()) {
                    Ok(tx) => threads.push(SpawnThread { tx, busy_since: None }),
                    Err(err) => {
                        let request =
                            waiting.pop_front().expect("the branch runs while a request waits");
                        let _ = request.reply.send(Err(err));
                    }
                }
            }
        }
    }
}

/// Whether `key` starts with one of `prefixes`, ignoring ASCII case: Windows variable names
/// ignore case, so `zebra_` and `Zebra_` count too.
fn is_scrubbed(key: &std::ffi::OsStr, prefixes: &[&str]) -> bool {
    let key = key.as_encoded_bytes();
    prefixes.iter().any(|prefix| {
        key.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

/// Removes the inherited variables every node's environment loses ([`impls::SCRUB_ENV`]) from
/// `cmd`'s and sets `imp`'s own.
fn set_env(cmd: &mut Command, imp: &Impl) {
    for (key, _) in std::env::vars_os() {
        if is_scrubbed(&key, impls::SCRUB_ENV) {
            cmd.env_remove(key);
        }
    }
    cmd.envs(imp.set_env.iter().copied());
}

/// A child that keeps none of this process's descriptors but its standard streams. On Unix it
/// closes every IPv4 and IPv6 socket of this process as soon as it is forked, and every other
/// descriptor when it runs its program, so a port probe made on another thread as it was forked
/// is in the child for only a moment; elsewhere nothing changes. zebrad and its `--version`
/// child are spawned so.
pub trait InheritNone {
    /// Makes the child keep none of this process's descriptors but its standard streams.
    fn inherit_none(&mut self) -> &mut Self;
}

impl InheritNone for std::process::Command {
    fn inherit_none(&mut self) -> &mut Self {
        #[cfg(unix)]
        unix::inherit_none(self);
        self
    }
}

impl InheritNone for Command {
    fn inherit_none(&mut self) -> &mut Self {
        self.as_std_mut().inherit_none();
        self
    }
}

/// A `--version` probe process placed in its own process group (Unix) or kill-on-close job
/// (Windows), so any descendants it spawns are killed as soon as the probe finishes or times out.
pub(crate) struct VersionChild {
    pub child: Child,
    #[cfg(unix)]
    pid: Option<u32>,
    #[cfg(windows)]
    job: windows::Job,
}

impl Drop for VersionChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            let _ = unix::kill_group(pid);
        }
        #[cfg(windows)]
        {
            let _ = self.job.terminate();
        }
    }
}

/// Spawns `binary --version` with `imp`'s environment, piped output, none of the launcher's
/// other descriptors (on Unix, as zebrad), and full process-tree cleanup on drop
/// ([`crate::impls::check_program`]).
pub(crate) fn spawn_version(imp: &Impl, binary: &Path) -> io::Result<VersionChild> {
    let mut cmd = Command::new(binary);
    cmd.arg("--version").stdin(Stdio::null());
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    set_env(&mut cmd, imp);
    #[cfg(unix)]
    {
        cmd.process_group(0);
        unix::inherit_none(cmd.as_std_mut());
    }
    #[cfg(windows)]
    windows::prepare(&mut cmd);
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let pid = child.id();
    #[cfg(windows)]
    let job = match windows::attach_job(&child, true) {
        Ok(job) => job,
        Err(err) => {
            let _ = child.start_kill();
            return Err(err);
        }
    };
    Ok(VersionChild {
        child,
        #[cfg(unix)]
        pid,
        #[cfg(windows)]
        job,
    })
}

/// Spawns on the calling thread. See the module docs for why that matters.
fn spawn_here(command: &ZebradCommand) -> io::Result<SpawnedChild> {
    debug_assert!(
        command.stops_when_launcher_dies(),
        "kill_on_launcher_exit must stay on until shutdown_on_stdin_close is on"
    );
    let mut cmd = Command::new(&command.binary);
    cmd.arg("-c").arg(&command.config).arg("start");
    if command.shutdown_on_stdin_close {
        cmd.arg(SHUTDOWN_ON_STDIN_CLOSE_ARG);
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.args(&command.extra_args);
    set_env(&mut cmd, command.imp);
    cmd.envs(
        command
            .env
            .iter()
            .map(|(k, v)| (k.as_os_str(), v.as_os_str())),
    );
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    unix::prepare(&mut cmd);
    #[cfg(windows)]
    windows::prepare(&mut cmd);

    #[cfg(target_os = "linux")]
    let pre_exe = std::fs::File::open(&command.binary).ok();

    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut child = cmd.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("the spawned zebrad has no pid"))?;
    // At once, so another node's pid file check never takes it for a
    // leftover; a failure below frees the slot again.
    let launched = Launched::register(pid);
    #[cfg(target_os = "linux")]
    let exe = {
        use std::os::unix::fs::{FileExt, MetadataExt};
        let is_shebang = pre_exe.as_ref().is_some_and(|file| {
            let mut magic = [0u8; 2];
            matches!(file.read_at(&mut magic, 0), Ok(2)) && &magic == b"#!"
        });
        if is_shebang {
            // For `#!` test wrappers the kernel maps the interpreter into `/proc/<pid>/exe`,
            // so verify the script file across `spawn()` by matching `(dev, ino)` and hashing
            // the post-spawn handle.
            match (pre_exe, std::fs::File::open(&command.binary).ok()) {
                (Some(pre), Some(post)) => match (pre.metadata(), post.metadata()) {
                    (Ok(a), Ok(b)) if a.dev() == b.dev() && a.ino() == b.ino() => Some(post),
                    _ => None,
                },
                _ => None,
            }
        } else {
            std::fs::File::open(format!("/proc/{pid}/exe")).ok()
        }
    };

    #[cfg(windows)]
    let job = match windows::attach_job(&child, command.kill_on_launcher_exit) {
        Ok(job) => job,
        Err(err) => {
            // The child is still suspended; kill_on_drop finishes it off.
            let _ = child.start_kill();
            return Err(err);
        }
    };

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("zebrad stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("zebrad stderr was not piped"))?;
    let stdin = child.stdin.take();

    Ok(SpawnedChild {
        handle: ChildHandle {
            pid,
            _launched: launched,
            stdin,
            #[cfg(windows)]
            job: Arc::new(job),
        },
        child,
        stdout,
        stderr,
        #[cfg(target_os = "linux")]
        exe,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::{Launched, ZebradCommand, impls, is_scrubbed, launched_here};

    /// The spawner counts the processes its thread spawned, for every clone, and not a
    /// spawn that failed.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_spawner_counts_the_processes_its_thread_spawned() {
        let spawner = super::Spawner::new(tokio::runtime::Handle::current())
            .expect("the spawner thread starts");
        let missing = ZebradCommand::new("/nonexistent/zebrad", "zebrad.toml");
        assert!(spawner.spawn(missing).await.is_err());
        assert_eq!(spawner.spawned(), 0, "a spawn that failed is not counted");

        // `true` ignores `-c zebrad.toml start` and exits.
        let mut spawned = spawner
            .clone()
            .spawn(ZebradCommand::new("true", "zebrad.toml"))
            .await
            .expect("true spawns");
        spawned.child.wait().await.expect("true exits");
        assert_eq!(spawner.spawned(), 1, "a clone spawns on the same thread");
    }

    #[test]
    fn a_launched_pid_is_known_until_its_handle_goes() {
        // No real process: the table only holds numbers.
        let pid = u32::MAX - 7;
        assert!(!launched_here(pid));
        let launched = Launched::register(pid);
        assert!(launched_here(pid));
        drop(launched);
        assert!(!launched_here(pid), "the slot is free again");
        assert!(!launched_here(0), "0 marks a free slot, never a pid");
    }

    #[test]
    fn zebrad_stays_stoppable_when_the_launcher_dies() {
        let mut command = ZebradCommand::new("zebrad", "zebrad.toml");
        assert!(command.stops_when_launcher_dies(), "the default pairing");
        command.kill_on_launcher_exit = false;
        assert!(
            !command.stops_when_launcher_dies(),
            "turning the job limit off needs the stdin-close mode"
        );
        command.shutdown_on_stdin_close = true;
        assert!(command.stops_when_launcher_dies());
    }

    #[test]
    fn a_stop_is_graceful_with_stdin_close_or_a_signal() {
        let mut command = ZebradCommand::new("zebrad", "zebrad.toml");
        assert_eq!(command.stop_is_graceful(), cfg!(unix));
        command.shutdown_on_stdin_close = true;
        assert!(command.stop_is_graceful());
    }

    /// Zakura reads `ZAKURA_*` as well as `ZEBRA_*`, and fails on a key it does not know:
    /// both prefixes, and Zeal's own, are removed in any case, for either implementation.
    #[test]
    fn both_prefixes_and_zeals_are_removed_in_any_case() {
        for key in [
            "ZEBRA_NETWORK__NETWORK",
            "zebra_rpc__listen_addr",
            "Zebra_X",
            "ZEBRA_",
            "ZAKURA_X",
            "zakura_network__network",
            "Zeal_Footprint_Secs",
        ] {
            assert!(is_scrubbed(OsStr::new(key), impls::SCRUB_ENV), "{key}");
        }
        for key in ["ZEBRA", "ZEBRAD_X", "ZAKURAD_X", "PATH", "MY_ZAKURA_X", ""] {
            assert!(!is_scrubbed(OsStr::new(key), impls::SCRUB_ENV), "{key}");
        }
    }

    /// Windows: dropping the run's handle ends a kill-on-close job although a sampler's read
    /// still holds it, and leaves a job without the limit running, as closing it would.
    #[cfg(windows)]
    #[test]
    fn dropping_the_handle_ends_the_job_while_a_read_holds_it() {
        use std::{
            os::windows::io::AsRawHandle,
            process::{Child, Command, Stdio},
            sync::Arc,
            time::{Duration, Instant, SystemTime},
        };

        use super::{ChildHandle, windows::Job};

        let in_job = |kill_on_close| {
            let ping = Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(Stdio::null())
                .spawn()
                .expect("ping starts");
            let job = Job::new(kill_on_close).expect("a job");
            job.assign(ping.as_raw_handle())
                .expect("ping joins the job");
            let handle = ChildHandle {
                pid: ping.id(),
                _launched: Launched::register(ping.id()),
                stdin: None,
                job: Arc::new(job),
            };
            (ping, handle)
        };
        let exited = |ping: &mut Child| ping.try_wait().expect("ping's status").is_some();

        let (mut ping, handle) = in_job(true);
        let probe = handle.probe(1, SystemTime::now(), Instant::now());
        // A read in flight, as the sampler's holds it.
        let read = probe.job.upgrade().expect("the run's job");
        drop(handle);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !exited(&mut ping) {
            assert!(
                Instant::now() < deadline,
                "ping outlived the run's handle while a read held the job"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(read);

        let (mut ping, handle) = in_job(false);
        drop(handle);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!exited(&mut ping), "a job without the limit kills nothing");
        ping.kill().expect("ping is killed");
        ping.wait().expect("ping ends");
    }
}
