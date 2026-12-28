//! Short-lived owner of one action. No VM or libkrun state lives here.
use crate::{Result, err, sys};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const GRACE: Duration = Duration::from_millis(250);
const CANCELLED: i32 = 130;
const TIMED_OUT: i32 = 124;

/// An ignored SIGCHLD can be inherited across exec and would auto-reap children.
pub(super) fn reset_sigchld() -> io::Result<()> {
    // SAFETY: SIG_DFL is an allowed disposition and installs no Rust callback.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The worker blocks SIGTERM (see `vmm::stop_on_term`), and children inherit the mask.
fn unblock_sigterm() -> io::Result<()> {
    // SAFETY: sigemptyset and sigaddset initialize the set before it is read, and the old
    // mask is not requested.
    let rc = unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut())
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok(())
}

/// libkrun can leave non-CLOEXEC VM disks and sockets in the worker. Close any
/// inherited descriptors here, before starting threads or launching the script.
fn close_inherited_fds() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: closes only descriptors >= 3 in this single-threaded helper before spawning.
        if unsafe { libc::syscall(libc::SYS_close_range, 3usize, u32::MAX as usize, 0usize) } == 0 {
            return Ok(());
        }
    }
    #[cfg(target_os = "linux")]
    let directory = "/proc/self/fd";
    #[cfg(target_os = "macos")]
    let directory = "/dev/fd";
    let mut inherited = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        if let Some(fd) = entry?
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
            && fd >= 3
        {
            inherited.push(fd);
        }
    }
    // The directory iterator has already closed its FD. No thread can open a
    // replacement, so EBADF for that entry is harmless.
    for fd in inherited {
        // SAFETY: these are inherited raw descriptors, not stdio or owned FDs.
        unsafe { libc::close(fd) };
    }
    Ok(())
}

/// The worker passes one control socket as stdin and the guest output as stdout.
pub fn run(input_len: usize, timeout: u32, path: &Path, args: Vec<OsString>) -> Result<i32> {
    if input_len > super::MAX_REQUEST {
        return Err(err("invalid action input length"));
    }
    close_inherited_fds()?;
    // A copy of stdin, the control socket: taking over fd 0 itself would need unsafe.
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut input = vec![0; input_len];
    match control.read_exact(&mut input) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(CANCELLED),
        Err(e) => return Err(e.into()),
    }
    if sys::poll(
        &mut [sys::pollfd(control.as_raw_fd(), libc::POLLIN)],
        Some(Duration::ZERO),
    )? {
        return Ok(CANCELLED);
    }

    reset_sigchld()?;
    unblock_sigterm()?;
    let (finished, notify) = UnixStream::pair()?;
    let mut command = Command::new(path);
    command
        .args(args)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // The main script leads its own group. It and its descendants can still leave
    // it, so signal_group also signals the script by ID. Without pre_exec, std can
    // use posix_spawn, which is faster than fork on macOS.
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| err(format!("{}: {e}", path.display())))?;
    let pid = child.id() as libc::pid_t;
    let deadline = (timeout != 0).then(|| Instant::now() + Duration::from_secs(timeout.into()));
    // WNOWAIT pins the group's ID until after the final signal. Reaping the leader
    // here instead would permit a reused ID to target an unrelated process group.
    let observed = thread::Builder::new().spawn(move || {
        let result = observe_exit(pid);
        drop(notify);
        result
    });
    let end = match &observed {
        Ok(_) => feed(child.stdin.take(), input)
            .and_then(|()| wait_for_end(control.as_fd(), finished.as_fd(), deadline)),
        Err(e) => Err(e.kind().into()),
    };
    if !matches!(end, Ok(End::Exited)) {
        signal_group(pid, libc::SIGTERM);
        thread::sleep(GRACE);
    }
    signal_group(pid, libc::SIGKILL);
    // Join before reaping: the observer must not see a recycled child ID.
    let observation: Result<()> = match observed {
        Ok(handle) => match handle.join() {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(err("action exit observer panicked")),
        },
        Err(e) => Err(e.into()),
    };
    let status = child.wait();
    observation?;
    let (end, status) = (end?, status?);
    Ok(match end {
        End::Exited => sys::status_code(status),
        End::Cancelled => CANCELLED,
        End::TimedOut => TIMED_OUT,
    })
}

/// The script can exit early or leave stdin open in a daemon. Do not wait for the
/// writer; this helper's exit closes it in either case.
fn feed(stdin: Option<ChildStdin>, input: Vec<u8>) -> io::Result<()> {
    if let Some(mut stdin) = stdin {
        thread::Builder::new().spawn(move || stdin.write_all(&input))?;
    }
    Ok(())
}

/// Returns once the script exits, leaving it unreaped. Orphans the script leaves
/// behind are reaped by the system.
fn observe_exit(pid: libc::pid_t) -> io::Result<()> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        let (id, options) = (pid as libc::id_t, libc::WEXITED | libc::WNOWAIT);
        // SAFETY: waitid writes into the supplied siginfo_t.
        if unsafe { libc::waitid(libc::P_PID, id, info.as_mut_ptr(), options) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub(super) fn signal_group(pid: libc::pid_t, signal: libc::c_int) {
    // The script can move itself to another group in this session, so it is also
    // signalled by its ID, which stays reserved while it is unreaped.
    // SAFETY: kill has no memory preconditions; pid is our unreaped child.
    unsafe { libc::kill(pid, signal) };
    // SAFETY: negative pid addresses the still-reserved group; not the monitor.
    if unsafe { libc::kill(-pid, signal) } < 0 {
        let e = io::Error::last_os_error();
        // EPERM: no member could be signalled. macOS reports it when only the
        // unreaped leader is left.
        if matches!(e.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
            return;
        }
        eprintln!("omvm: signal action group: {e}");
    }
}

/// How waiting for the script ended.
enum End {
    /// The script exited by itself.
    Exited,
    /// The worker closed or wrote to the control socket.
    Cancelled,
    /// The action's deadline passed.
    TimedOut,
}

fn wait_for_end(
    control: BorrowedFd<'_>,
    finished: BorrowedFd<'_>,
    deadline: Option<Instant>,
) -> io::Result<End> {
    let mut fds = [control, finished].map(|fd| sys::pollfd(fd.as_raw_fd(), libc::POLLIN));
    loop {
        let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
        if sys::poll(&mut fds, left)? {
            return Ok(if fds[1].revents != 0 {
                End::Exited
            } else {
                End::Cancelled
            });
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Ok(End::TimedOut);
        }
    }
}
