use std::{io, mem::MaybeUninit};

const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

/// struct proc_uniqidentifierinfo in XNU's sys/proc_info.h.
#[repr(C)]
struct Identity {
    uuid: [u8; 16],
    unique_id: u64,
    parent_unique_id: u64,
    pid_version: i32,
    reserved: [u32; 5],
}

unsafe extern "C" {
    /// libproc.h, macOS 14.2 and later.
    fn proc_signal_with_audittoken(token: *mut [u32; 8], sig: libc::c_int) -> libc::c_int;
}

/// A PID and its generation, which the kernel checks before delivering a signal.
pub struct Process {
    pid: libc::pid_t,
    version: i32,
}

impl Process {
    /// macOS has no PID namespaces, so a held lease identifies the worker (see lifecycle::kill).
    pub fn pin(pid: libc::pid_t, _lease: &std::path::Path) -> io::Result<Self> {
        let mut identity = MaybeUninit::<Identity>::uninit();
        let size = size_of::<Identity>() as libc::c_int;
        // SAFETY: this flavor writes a proc_uniqidentifierinfo into the buffer.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDUNIQIDENTIFIERINFO,
                0,
                identity.as_mut_ptr().cast(),
                size,
            )
        };
        if read != size {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: proc_pidinfo filled the whole buffer.
        let version = unsafe { identity.assume_init() }.pid_version;
        Ok(Self { pid, version })
    }

    pub fn kill(&self) -> io::Result<()> {
        // audit_token_t holds the PID at 5 and its generation at 7.
        let mut token = [0; 8];
        token[5] = self.pid as u32;
        token[7] = self.version as u32;
        // SAFETY: token is a valid audit_token_t.
        let rc = unsafe { proc_signal_with_audittoken(&mut token, libc::SIGKILL) };
        if rc != 0 && rc != libc::ESRCH {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(())
    }
}
