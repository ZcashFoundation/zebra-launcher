//! Unix process control: process groups, inherited descriptors, the parent-death
//! signal, signals, and the liveness and executable checks behind the pid file.

use std::{io, path::PathBuf};

use nix::{
    errno::Errno,
    libc,
    sys::{
        resource::{Resource, getrlimit},
        signal::{Signal, kill, killpg},
    },
    unistd::Pid,
};

/// Puts zebrad in its own process group, so an escalated kill reaches anything
/// it started, keeps it from inheriting the launcher's descriptors
/// ([`inherit_none`]), and on Linux makes the kernel send it `SIGTERM` if the
/// spawning thread dies.
pub(super) fn prepare(cmd: &mut tokio::process::Command) {
    cmd.process_group(0);
    inherit_none(cmd.as_std_mut());
    #[cfg(target_os = "linux")]
    {
        // SAFETY: the closure runs in the forked child before exec and only
        // performs the prctl syscall, which is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                nix::sys::prctl::set_pdeathsig(Signal::SIGTERM).map_err(io::Error::from)
            });
        }
    }
}

/// The most descriptors [`inherit_none`] goes through: far more than the launcher opens, and
/// few enough for the child to go through in a few milliseconds.
const MAX_FDS: libc::rlim_t = 65_536;

/// Makes the child keep none of the launcher's descriptors but its standard streams: as soon as
/// it is forked it closes every IPv4 and IPv6 socket, and marks every other descriptor
/// close-on-exec, so that it closes those too when it runs its program.
///
/// A forked child holds every descriptor that was open at its fork, close-on-exec or not, until
/// it closes it: when it runs its program if the flag is on, else for as long as it runs. macOS
/// cannot make a socket close-on-exec as it makes it: std, tokio and socket2 set the flag with a
/// second call, so a child forked on another thread between the two calls would keep the socket
/// for as long as it runs. And a child whose program sits on a share that stopped answering does
/// not run it for minutes, while the spawner gives the next spawn another thread
/// ([`super::SPAWN_STALL`]). Either way, a port probe made for another node as the child was
/// forked binds the child's copy too. macOS refuses a later bind of that exact address while the
/// copy is open, `SO_REUSEADDR` or not, and a copy of a UDP probe holds its port on every Unix:
/// that node's zebrad fails to listen, or its next check finds the port in use. Closed at once, a
/// socket stays in the child only until this loop reaches it, moments after the fork. Other
/// descriptors hold no port, and std reports a failed exec through one: a pipe, or on Linux a
/// Unix socket.
///
/// A hook means fork and exec, also on macOS, which otherwise spawns with `posix_spawn`.
pub(super) fn inherit_none(cmd: &mut std::process::Command) {
    use std::{mem::MaybeUninit, os::unix::process::CommandExt};

    // Read before the fork: the child may only make async-signal-safe calls.
    let end = getrlimit(Resource::RLIMIT_NOFILE).map_or(MAX_FDS, |(soft, _)| soft.min(MAX_FDS));
    let end = libc::c_int::try_from(end).expect("at most MAX_FDS, which fits in a c_int");
    let storage = std::mem::size_of::<libc::sockaddr_storage>();
    let storage = libc::socklen_t::try_from(storage).expect("128 bytes fit in a socklen_t");
    // SAFETY: the closure runs in the forked child before exec and only makes the fstat,
    // getsockname, close and fcntl system calls, on buffers on its own stack: no allocation and
    // no lock.
    unsafe {
        cmd.pre_exec(move || {
            for fd in 3..end {
                let mut stat = MaybeUninit::<libc::stat>::uninit();
                // A descriptor that is not open fails with EBADF, and is passed over.
                if libc::fstat(fd, stat.as_mut_ptr()) != 0 {
                    continue;
                }
                let inet = stat.assume_init_ref().st_mode & libc::S_IFMT == libc::S_IFSOCK && {
                    // An unbound socket has its family too.
                    let mut addr = MaybeUninit::<libc::sockaddr_storage>::zeroed();
                    let mut len = storage;
                    libc::getsockname(fd, addr.as_mut_ptr().cast(), &raw mut len) == 0
                        && matches!(
                            libc::c_int::from(addr.assume_init_ref().ss_family),
                            libc::AF_INET | libc::AF_INET6
                        )
                };
                if inet {
                    libc::close(fd);
                } else {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            Ok(())
        });
    }
}

fn pid(pid: u32) -> io::Result<Pid> {
    i32::try_from(pid)
        .map(Pid::from_raw)
        .map_err(|_| io::Error::other("pid does not fit in a pid_t"))
}

/// Sends `SIGTERM` to zebrad. A process that is already gone is not an
/// error: it exited on its own just before the stop request.
pub(super) fn terminate(raw: u32) -> io::Result<()> {
    ignore_gone(kill(pid(raw)?, Signal::SIGTERM))
}

/// Sends `SIGKILL` to `raw` alone: a stale zebrad that outlived its grace period. A process
/// that is already gone is not an error.
pub(super) fn kill_pid(raw: u32) -> io::Result<()> {
    ignore_gone(kill(pid(raw)?, Signal::SIGKILL))
}

/// Maps `ESRCH` (no such process) to success.
fn ignore_gone(result: nix::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(err) => Err(io::Error::from(err)),
    }
}

/// Sends `SIGKILL` to zebrad's process group and to zebrad itself. A process
/// that is already gone is not an error.
pub(super) fn kill_group(raw: u32) -> io::Result<()> {
    let pid = pid(raw)?;
    ignore_gone(killpg(pid, Signal::SIGKILL))?;
    ignore_gone(kill(pid, Signal::SIGKILL))
}

/// Returns true when a process with `pid` exists, also when it belongs to
/// another user.
pub(super) fn is_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // Signal 0 performs the permission and existence checks without sending anything.
    match kill(Pid::from_raw(pid), None) {
        Ok(()) => true,
        // The process exists but belongs to another user.
        Err(Errno::EPERM) => true,
        Err(_) => false,
    }
}

/// Returns true when `pid` exists and this user has permission to signal it.
pub(super) fn can_signal(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    kill(Pid::from_raw(pid), None).is_ok()
}

/// The executable of the running process `pid`, if the platform tells us.
#[cfg(target_os = "linux")]
pub(super) fn executable_of(pid: u32) -> Option<PathBuf> {
    let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    // A binary replaced or removed since the process started reads as
    // "<path> (deleted)".
    let link = match link.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(stripped) => PathBuf::from(stripped),
        None => link,
    };
    Some(link)
}

/// The executable of the running process `pid`, if the platform tells us.
#[cfg(target_os = "macos")]
pub(super) fn executable_of(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    let pid = libc::c_int::try_from(pid).ok()?;
    let mut buf = vec![0u8; usize::try_from(libc::PROC_PIDPATHINFO_MAXSIZE).ok()?];
    let size = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is writable for `size` bytes for the duration of the call.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), size) };
    let len = usize::try_from(len).ok().filter(|&len| len > 0)?;
    buf.truncate(len);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

/// Other Unixes cannot tell; the pid alone is trusted.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn executable_of(_pid: u32) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signalling_an_exited_process_is_not_an_error() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("a trivial child process spawns");
        let pid = child.id();
        child.wait().expect("the child exits");
        terminate(pid).expect("terminate ignores a vanished process");
        kill_group(pid).expect("kill_group ignores a vanished process");
    }
}
