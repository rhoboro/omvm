//! A VM's directory: its files and sockets, its locks, and whether its worker runs.
mod create;
pub use create::{Base, NewVm};

use crate::{
    Result, VERSION,
    config::Config,
    disk::{self, Disk},
    err, file,
    lock::{self, LifecycleGuard},
    name,
};
use std::error::Error;
use std::fs::{self, File, Permissions, TryLockError};
use std::io;
use std::ops::Deref;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONFIG: &str = "config";
pub const GUEST_CONFIG: &str = "guest-config";
pub const CLIENT_KEY: &str = "id_ed25519";
/// The public half of CLIENT_KEY, in GUEST_CONFIG.
pub const AUTHORIZED_KEY: &str = "key.pub";
/// The guest's sshd key, in GUEST_CONFIG with its public half.
pub const HOST_KEY: &str = "ssh_host_ed25519_key";
const KNOWN_HOSTS: &str = "known_hosts";
pub const PROVISIONED: &str = "provisioned";
/// How long to let a `locked` probe finish before trying its lock again.
const PROBE_INTERVAL: Duration = Duration::from_millis(1);
/// How long a VM may take to start, until its sshd answers.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);

pub fn state_path(home: &Path) -> PathBuf {
    std::env::var_os("OMVM_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share/omvm"))
}

pub fn state_dir(home: &Path) -> Result<PathBuf> {
    let path = state_path(home);
    file::create_private_dir(&path)?;
    let meta = fs::metadata(&path)?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(err(
            "OMVM_HOME must be owned by the current user and not writable by others",
        ));
    }
    file::create_private_dir(&path.join(lock::DIR))?;
    Ok(path.canonicalize()?)
}

/// Whether `dir` is a VM's, even if its configuration is missing or unreadable.
fn is_vm(dir: &Path) -> Result<bool> {
    let exists = |entry| dir.join(entry).try_exists();
    match exists(CONFIG).and_then(|found| Ok(found || exists(GUEST_CONFIG)?)) {
        // `dir` is a file.
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(false),
        result => result.map_err(|e| err(format!("look for a VM in {}: {e}", dir.display()))),
    }
}

/// Includes directories that cannot be read, so that one does not hide the other VMs.
/// Using such a VM reports the error.
pub fn names(state: &Path) -> Result<Vec<String>> {
    name::list(state, |dir| is_vm(dir).unwrap_or(true))
}

/// Saved VMs by name.
pub fn list(state: &Path) -> Result<impl Iterator<Item = Vm>> {
    // name::list keeps only valid names.
    Ok(names(state)?.into_iter().map(|name| Vm {
        dir: state.join(name),
    }))
}

/// What a worker records in its lease: its PID, then the omvm release it runs.
/// The PID stays first, so any release can kill an older worker.
pub fn lease_text(pid: u32) -> String {
    format!("{pid}\n{VERSION}\n")
}

/// The VM `name` in the state directory `state`. Its directory is `state/name`.
#[derive(Clone)]
pub struct Vm {
    /// Always constructed by joining a validated ASCII name to the state directory.
    dir: PathBuf,
}

/// A VM whose lifecycle lock is held. Functions that need the lock take a reference.
pub struct LockedVm {
    vm: Vm,
    lock: LifecycleGuard,
}

/// A VM that stays stopped, since starting it takes a `LockedVm`. It therefore dereferences
/// only to `Vm`.
pub struct StoppedVm(LockedVm);

/// The exclusive lease held by the launcher before the worker inherits it.
pub struct WorkerLease(File);

impl WorkerLease {
    pub fn into_worker_fd(self) -> io::Result<OwnedFd> {
        // The previous worker's PID must not be mistaken for the new one's.
        self.0.set_len(0)?;
        Ok(self.0.into())
    }

    #[cfg(test)]
    pub fn unlock(&self) -> io::Result<()> {
        self.0.unlock()
    }
}

impl Vm {
    /// Checks only the name: the VM's directory may not exist.
    fn named(state: &Path, name: &str) -> Result<Self> {
        name::check("VM", name)?;
        Ok(Self {
            dir: state.join(name),
        })
    }

    pub fn load(state: &Path, name: &str) -> Result<Self> {
        let vm = Self::named(state, name)?;
        if !is_vm(vm.dir())? {
            return Err(not_found(name));
        }
        Ok(vm)
    }

    /// Waits for the lifecycle lock. The VM may have been deleted or replaced meanwhile.
    pub fn lock(self) -> Result<LockedVm> {
        Ok(LockedVm {
            lock: lock::lifecycle(self.state(), self.name())?,
            vm: self,
        })
    }

    /// The VM whose directory is `dir`, as `omvm __worker` receives it.
    pub fn load_dir(dir: &Path) -> Result<Self> {
        let not_vm = || err(format!("{} is not a VM directory", dir.display()));
        let state = dir.parent().ok_or_else(not_vm)?;
        let name = dir.file_name().and_then(|name| name.to_str());
        Self::load(state, name.ok_or_else(not_vm)?)
    }

    pub fn state(&self) -> &Path {
        self.dir.parent().expect("VM directory has a parent")
    }

    pub fn name(&self) -> &str {
        self.dir
            .file_name()
            .and_then(|s| s.to_str())
            .expect("validated VM name")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Read only where needed, so a VM with a broken configuration can still be deleted.
    pub fn config(&self) -> Result<Config> {
        fs::read_to_string(self.dir().join(CONFIG))
            .map_err(Into::into)
            .and_then(|text| Config::parse(&text))
            .map_err(|e| err(format!("read configuration of VM {}: {e}", self.name())))
    }

    pub fn provisioned(&self) -> PathBuf {
        self.dir().join(PROVISIONED)
    }

    pub fn ssh_alias(&self) -> String {
        format!("{}.omvm", self.name())
    }

    pub fn client_key(&self) -> PathBuf {
        self.dir().join(CLIENT_KEY)
    }

    pub fn known_hosts(&self) -> PathBuf {
        self.dir().join(KNOWN_HOSTS)
    }

    pub fn guest_config(&self) -> PathBuf {
        self.dir().join(GUEST_CONFIG)
    }

    /// Host end of the guest's sshd, created by the worker.
    pub fn ssh_socket(&self) -> PathBuf {
        self.dir().join("ssh.sock")
    }

    /// Host end of the guest's stop requests, created by the worker.
    pub fn control_socket(&self) -> PathBuf {
        self.dir().join("ctl.sock")
    }

    /// Host end of the guest's overlay disk freezes, created by the worker.
    pub fn freeze_socket(&self) -> PathBuf {
        self.dir().join("freeze.sock")
    }

    /// Where the worker takes the guest's SSH agent requests.
    pub fn agent_socket(&self) -> PathBuf {
        self.dir().join("agent.sock")
    }

    /// Where the worker takes the guest's host action requests.
    pub fn action_socket(&self) -> PathBuf {
        self.dir().join("action.sock")
    }

    /// Host-only, never mapped into the guest.
    pub fn action_control_socket(&self) -> PathBuf {
        self.dir().join("actctl.sock")
    }

    /// Where the worker takes frames from the workers of VMs on the same networks.
    pub fn network_socket(&self) -> PathBuf {
        self.dir().join("net.sock")
    }

    /// The sockets that the worker creates in the VM directory, except the NAT's.
    pub fn sockets(&self) -> [PathBuf; 7] {
        [
            self.ssh_socket(),
            self.control_socket(),
            self.freeze_socket(),
            self.agent_socket(),
            self.action_socket(),
            self.action_control_socket(),
            self.network_socket(),
        ]
    }

    /// The generation of the private networks whose names the guest got last.
    pub fn hosts_generation(&self) -> PathBuf {
        self.dir().join("hosts-generation")
    }

    /// The guest's console of the latest boot.
    pub fn console_log(&self) -> PathBuf {
        self.dir().join("console.log")
    }

    /// Exists if the latest start was a rescue.
    pub fn rescue(&self) -> PathBuf {
        self.dir().join("rescue")
    }

    /// Locked by the worker for its whole life; holds the worker's PID.
    pub fn lease_path(&self) -> PathBuf {
        self.dir().join("lease")
    }

    pub fn worker_pid(&self) -> Result<libc::pid_t> {
        let lease = self.lease_path();
        // kill(2) gives 0 and negative PIDs a different meaning.
        fs::read_to_string(&lease)?
            .lines()
            .next()
            .and_then(|line| line.parse().ok())
            .filter(|&pid| pid > 1)
            .ok_or_else(|| err(format!("{} has no worker PID", lease.display())))
    }

    /// Whether the running worker is from this release.
    pub fn worker_is_current(&self) -> Result<bool> {
        Ok(fs::read_to_string(self.lease_path())?.lines().nth(1) == Some(VERSION))
    }

    pub fn running(&self) -> Result<bool> {
        let lease = file::if_exists(File::open(self.lease_path()))?;
        Ok(lease.map_or(Ok(false), |lease| lock::held(&lease))?)
    }

    /// The host key never changes, so the generated ssh_config can pin it. `dir` is the
    /// VM's staging directory.
    pub fn write_known_hosts(&self, dir: &Path) -> Result<()> {
        let key = dir.join(GUEST_CONFIG).join(HOST_KEY).with_extension("pub");
        let key = fs::read_to_string(key)?;
        fs::write(
            dir.join(KNOWN_HOSTS),
            format!("{} {}\n", self.ssh_alias(), key.trim()),
        )
        .map_err(Into::into)
    }

    /// The VM directory itself, which is locked while init.sh runs.
    pub fn open_dir(&self) -> io::Result<File> {
        File::open(self.dir())
    }

    pub fn provisioning(&self) -> Result<bool> {
        Ok(lock::held(&self.open_dir()?)?)
    }

    /// Locks the VM whose open directory is `dir`. None if it was deleted, even if there
    /// is a new VM with the same name.
    pub fn lock_same(self, dir: &File) -> Result<Option<LockedVm>> {
        let vm = self.lock()?;
        let current = file::if_exists(fs::metadata(vm.dir()))?;
        let opened = dir.metadata()?;
        Ok(current
            .is_some_and(|current| file::same(&opened, &current))
            .then_some(vm))
    }
}

pub fn not_found(name: &str) -> Box<dyn Error + Send + Sync> {
    err(format!("VM {name} not found; see omvm list"))
}

impl Deref for LockedVm {
    type Target = Vm;

    fn deref(&self) -> &Vm {
        &self.vm
    }
}

impl LockedVm {
    pub fn load(state: &Path, name: &str) -> Result<Self> {
        Self::find(state, name)?.ok_or_else(|| not_found(name))
    }

    /// Looks after locking. None if there is no such VM.
    pub fn find(state: &Path, name: &str) -> Result<Option<Self>> {
        let vm = Vm::named(state, name)?.lock()?;
        Ok(is_vm(vm.dir())?.then_some(vm))
    }

    /// `find` for deletion with `-f`: a VM directory that still cannot be read after
    /// restoring its permissions counts as a VM.
    pub fn find_forced(state: &Path, name: &str) -> Result<Option<Self>> {
        let vm = Vm::named(state, name)?.lock()?;
        let found = is_vm(vm.dir()).or_else(|_| {
            // The lease in it tells whether a worker runs.
            fs::set_permissions(vm.dir(), Permissions::from_mode(0o700))?;
            is_vm(vm.dir())
        });
        Ok(found.unwrap_or(true).then_some(vm))
    }

    pub fn unlock(self) -> Vm {
        self.vm
    }

    pub fn into_stopped(self) -> Result<StoppedVm> {
        if self.running()? {
            return Err(err("VM is running; stop it first"));
        }
        Ok(StoppedVm(self))
    }

    /// The VM's lease, or None while a worker holds it.
    pub fn lease(&self) -> io::Result<Option<WorkerLease>> {
        let file = lock::open(&self.lease_path())?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(WorkerLease(file))),
                Err(TryLockError::WouldBlock) if lock::held(&file)? => return Ok(None),
                // Only a probe was in the way.
                Err(TryLockError::WouldBlock) => std::thread::sleep(PROBE_INTERVAL),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

impl Deref for StoppedVm {
    type Target = Vm;

    fn deref(&self) -> &Vm {
        &self.0
    }
}

impl StoppedVm {
    pub fn into_locked(self) -> LockedVm {
        self.0
    }

    pub fn save(&self, config: &Config) -> Result<()> {
        save_config(self.dir(), config)
    }

    /// Replaces `disk` with a resized copy; returns false at the same size. Syncing the
    /// directory after a successful rename is the caller's responsibility.
    pub fn resize(&self, disk: Disk, size_gib: u32) -> Result<bool> {
        disk.resize(&self.0.lock, size_gib)
    }
}

fn save_config(dir: &Path, config: &Config) -> Result<()> {
    Ok(file::save(&dir.join(CONFIG), &config.text())?)
}

/// Copy the overlay and the provisioning marker.
pub fn copy_overlay(from: &Path, to: &Path) -> Result<()> {
    disk::clone(&Disk::Overlay.path(from), &Disk::Overlay.path(to))?;
    let marker = from.join(PROVISIONED);
    if marker.is_file() {
        disk::clone(&marker, &to.join(PROVISIONED))?;
    }
    Ok(())
}

/// A VM named `vm` with an empty configuration, in a new scratch state directory that
/// the test removes.
#[cfg(test)]
pub fn scratch(name: &str) -> Vm {
    let state = crate::scratch(name);
    fs::create_dir(state.join(lock::DIR)).unwrap();
    fs::create_dir(state.join("vm")).unwrap();
    fs::write(state.join("vm").join(CONFIG), "").unwrap();
    Vm::load(&state, "vm").unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_do_not_look_like_a_worker() {
        let vm = scratch("lease").lock().unwrap();
        assert!(!vm.running().unwrap());
        assert!(!vm.lease_path().exists());
        // Closing is not enough to unlock: a process that another test is spawning
        // may briefly share the descriptor.
        vm.lease().unwrap().unwrap().unlock().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| (0..2000).for_each(|_| assert!(!vm.running().unwrap())));
            }
        });
        // A probe delays the lease but does not make it unavailable.
        let probe = File::open(vm.lease_path()).unwrap();
        probe.try_lock_shared().unwrap();
        std::thread::scope(|scope| {
            let lease = scope.spawn(|| vm.lease().unwrap());
            std::thread::sleep(Duration::from_millis(20));
            probe.unlock().unwrap();
            let lease = lease.join().unwrap().unwrap();
            assert!(vm.running().unwrap());
            assert!(vm.lease().unwrap().is_none());
            lease.unlock().unwrap();
        });
        assert!(!vm.running().unwrap());
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn a_running_vm_is_not_a_stopped_one() {
        let vm = scratch("stopped").lock().unwrap();
        let state = vm.state().to_owned();
        let vm = vm.into_stopped().unwrap().into_locked();
        let lease = vm.lease().unwrap().unwrap();
        assert!(vm.into_stopped().is_err());
        drop(lease);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn leases_name_a_killable_worker_and_its_release() {
        let vm = scratch("worker");
        fs::write(vm.lease_path(), lease_text(1234)).unwrap();
        assert_eq!(vm.worker_pid().unwrap(), 1234);
        assert!(vm.worker_is_current().unwrap());
        fs::write(vm.lease_path(), "1234\n0.0.0\n").unwrap();
        assert!(!vm.worker_is_current().unwrap());
        // kill(2) treats these PIDs specially.
        for bad in ["", "0\n", "1\n", "-1\n", "x\n"] {
            fs::write(vm.lease_path(), bad).unwrap();
            assert!(vm.worker_pid().is_err(), "{bad:?}");
        }
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn a_vm_is_found_only_by_a_valid_name_in_its_state_directory() {
        let vm = scratch("load");
        let state = vm.state();
        let loaded = Vm::load_dir(vm.dir()).unwrap();
        assert_eq!((loaded.state(), loaded.name()), (state, "vm"));
        for dir in [Path::new("/"), &state.join("other")] {
            assert!(Vm::load_dir(dir).is_err(), "{}", dir.display());
        }
        // Rejected by its name, though it has a configuration.
        let invalid = state.join("-vm");
        fs::create_dir(&invalid).unwrap();
        fs::write(invalid.join(CONFIG), "").unwrap();
        let e = Vm::load_dir(&invalid).err().unwrap();
        assert!(e.to_string().starts_with("invalid VM name"), "{e}");
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_deleted_or_recreated_vm_is_not_the_opened_one() {
        let vm = scratch("identity");
        let dir = vm.open_dir().unwrap();
        let same = || vm.clone().lock_same(&dir).unwrap().is_some();
        assert!(same());
        dir.lock().unwrap();
        assert!(vm.provisioning().unwrap());
        crate::atomic_dir::remove(vm.dir()).unwrap();
        assert!(!same());
        fs::create_dir(vm.dir()).unwrap();
        assert!(!same());
        assert!(!vm.provisioning().unwrap());
        fs::remove_dir_all(vm.state()).unwrap();
    }
}
