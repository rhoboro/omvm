//! Locks between omvm processes: flocks on files in the state directory's `.locks`.
use crate::{Result, name};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

/// The directory of the lock files, which the state directory holds.
pub const DIR: &str = ".locks";

/// Serializes state that VMs share: the base and images.
pub fn state(state: &Path) -> Result<File> {
    lock(&state.join(DIR).join(".state"))
}

/// Serializes changes to the VM `name`.
pub fn lifecycle(state: &Path, name: &str) -> Result<File> {
    name::check("VM", name)?;
    // Kept apart from the VM directory, so the lock outlives deletion and re-creation.
    lock(&state.join(DIR).join(name))
}

/// An exclusive flock on `path`, held until the returned file is closed.
fn lock(path: &Path) -> Result<File> {
    let file = open(path)?;
    file.lock()?;
    Ok(file)
}

/// Opens `path` for locking, creating it if needed.
pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Whether another process holds `file`'s exclusive lock. Probes share their lock,
/// so they never mistake each other for a holder.
pub fn held(file: &File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => file.unlock().map(|()| false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}
