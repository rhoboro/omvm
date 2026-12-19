use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::{fs, fs::File, io, path::Path};

/// A procfs process directory, which keeps referring to the same process.
pub struct Process(File);

impl Process {
    /// Fails unless the process is the worker holding `lease`: this /proc may number
    /// PIDs in another namespace than the worker's.
    pub fn pin(pid: libc::pid_t, lease: &Path) -> io::Result<Self> {
        let dir = File::open(format!("/proc/{pid}"))?;
        // Read through the pinned directory, so a reused PID cannot redirect it.
        let pinned = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let lease = fs::metadata(lease)?;
        let not_worker =
            || io::Error::other(format!("process {pid} in /proc is not the VM's worker"));
        let fd = lease_fd(&fs::read(format!("{pinned}/cmdline"))?).ok_or_else(not_worker)?;
        // A worker keeps its lease descriptor open for life, so one stat identifies it.
        let held = match fs::metadata(format!("{pinned}/fd/{fd}")) {
            Ok(held) => held,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(not_worker()),
            Err(e) => {
                let context = format!("cannot inspect descriptor {fd} of process {pid}: {e}");
                return Err(io::Error::new(e.kind(), context));
            }
        };
        if (held.dev(), held.ino()) != (lease.dev(), lease.ino()) {
            return Err(not_worker());
        }
        Ok(Self(dir))
    }

    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: pidfd_send_signal accepts a procfs process directory descriptor.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        let e = io::Error::last_os_error();
        if rc < 0 && e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
        Ok(())
    }
}

/// LEASE_FD in `EXE __worker VM_DIR LEASE_FD CONFIG_DIR`, the form of every release.
/// Like the worker, rejects the standard streams.
fn lease_fd(cmdline: &[u8]) -> Option<RawFd> {
    let mut args = cmdline.split(|&b| b == 0).skip(1);
    if args.next()? != b"__worker" {
        return None;
    }
    let fd = std::str::from_utf8(args.nth(1)?).ok()?.parse().ok()?;
    (fd >= 3).then_some(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lease_descriptor_comes_from_a_worker_command_line() {
        assert_eq!(
            lease_fd(b"/bin/omvm\0__worker\0/vm\x0012\0/config\0"),
            Some(12)
        );
        assert_eq!(lease_fd(b"/bin/omvm\0__proxy\0/vm\x0012\0/config\0"), None);
        assert_eq!(lease_fd(b"/bin/omvm\0__worker\0/vm\0"), None);
        assert_eq!(lease_fd(b"/bin/omvm\0__worker\0/vm\0x\0/config\0"), None);
        assert_eq!(lease_fd(b"/bin/omvm\0__worker\0/vm\x002\0/config\0"), None);
    }
}
