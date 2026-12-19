//! A handle to the VM's worker process that a forced stop signals. The handle keeps
//! referring to the process it was taken for, so it signals nothing once that process
//! has exited, even if its PID has been reused.
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
mod imp;

pub use imp::Process;
