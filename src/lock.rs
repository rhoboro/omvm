//! Locks between omvm processes: flocks on files in the state directory's `.locks`.
use crate::{Result, err, file, name};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The directory of the lock files, which the state directory holds.
pub const DIR: &str = ".locks";

/// Proof that the state lock is held. Functions that need it take a reference.
pub struct StateGuard {
    _file: File,
}

/// Serializes state that VMs share: the base and images.
pub fn state(state: &Path) -> Result<StateGuard> {
    Ok(StateGuard {
        _file: lock(&state.join(DIR).join(".state"))?,
    })
}

/// Proof that a VM's lifecycle lock is held. Functions that need it take a reference.
pub struct LifecycleGuard {
    _file: File,
}

/// Serializes changes to the VM `name`.
pub fn lifecycle(state: &Path, name: &str) -> Result<LifecycleGuard> {
    name::check("VM", name)?;
    // Kept apart from the VM directory, so the lock outlives deletion and re-creation.
    Ok(LifecycleGuard {
        _file: lock(&state.join(DIR).join(name))?,
    })
}

/// An exclusive flock on `path`, held until the returned file is closed.
fn lock(path: &Path) -> Result<File> {
    let file = open(path)?;
    file.lock()?;
    Ok(file)
}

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

/// `wait_free` for the file at `path`, which is free if it does not exist. Fails with
/// `timed_out` after `timeout`.
pub fn wait_released(
    path: &Path,
    timeout: Duration,
    timed_out: &str,
    on_tick: impl FnMut(),
) -> Result<()> {
    if let Some(file) = file::if_exists(File::open(path))?
        && !wait_free(file, timeout, on_tick)?
    {
        return Err(err(timed_out));
    }
    Ok(())
}

/// Waits until no process holds an exclusive lock on `file`, calling `on_tick` every
/// 100 ms while waiting. Returns `Ok(true)` once free, or `Ok(false)` on `timeout`.
/// After a timeout, a thread keeps waiting for the lock and releases it at once.
fn wait_free(file: File, timeout: Duration, mut on_tick: impl FnMut()) -> io::Result<bool> {
    const TICK: Duration = Duration::from_millis(100);
    if !held(&file)? {
        return Ok(true);
    }
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(file.lock_shared().and_then(|()| file.unlock()));
    });
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        match rx.recv_timeout(TICK.min(remaining)) {
            Ok(result) => return result.map(|()| true),
            Err(mpsc::RecvTimeoutError::Timeout) => on_tick(),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(false),
        }
    }
}
