//! A VM's directory: creation, its files and sockets, and whether its worker runs.
use crate::{
    Result, VERSION, atomic_dir, base,
    config::Config,
    disk::{self, Disk, check_command},
    err, file,
    lock::{self, LifecycleGuard, StateGuard},
    name, parallel,
};
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const CONFIG: &str = "config";
pub const GUEST_CONFIG: &str = "guest-config";
pub const CLIENT_KEY: &str = "id_ed25519";
pub const PROVISIONED: &str = "provisioned";
/// How long to let a `locked` probe finish before trying its lock again.
const PROBE_INTERVAL: Duration = Duration::from_millis(1);
/// How long a VM may take to start, until its sshd answers.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);
/// macOS limits a Unix socket path to 103 bytes plus the terminating NUL.
const MAX_SOCKET_PATH: usize = 103;

/// Where a new VM's root comes from.
pub enum Base {
    /// The base directory (see `base`) with an empty overlay of this size in GiB.
    Fresh(PathBuf, u32),
    /// A saved image directory (see `image`) and an optional overlay size override.
    Image(PathBuf, Option<u32>),
}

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
fn is_vm(dir: &Path) -> bool {
    dir.join(CONFIG).exists() || dir.join(GUEST_CONFIG).exists()
}

pub fn names(state: &Path) -> Result<Vec<String>> {
    name::list(state, is_vm)
}

/// Saved VMs by name.
pub fn list(state: &Path) -> Result<Vec<Vm>> {
    // name::list keeps only valid names.
    let vm = |name| Vm {
        state: state.to_owned(),
        name,
    };
    Ok(names(state)?.into_iter().map(vm).collect())
}

/// What a worker records in its lease: its PID, then the omvm release it runs.
/// The PID stays first, so any release can kill an older worker.
pub fn lease_text(pid: u32) -> String {
    format!("{pid}\n{VERSION}\n")
}

/// The VM `name` in the state directory `state`. Its directory is `state/name`.
pub struct Vm {
    state: PathBuf,
    /// Valid (see `name::check`), so it is a single path component.
    name: String,
}

/// A VM that does not exist yet. `create` makes its directory.
pub struct NewVm {
    vm: Vm,
}

/// The exclusive lease held by the launcher before the worker inherits it.
pub struct WorkerLease(File);

impl WorkerLease {
    pub fn prepare_worker_fd(&self) -> io::Result<RawFd> {
        // The previous worker's PID must not be mistaken for the new one's.
        self.0.set_len(0)?;
        Ok(self.0.as_raw_fd())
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
            state: state.to_owned(),
            name: name.to_owned(),
        })
    }

    pub fn load(state: &Path, name: &str) -> Result<Self> {
        let vm = Self::named(state, name)?;
        if !is_vm(&vm.dir()) {
            return Err(err(format!("VM {name} not found; see omvm list")));
        }
        Ok(vm)
    }

    /// The VM whose directory is `dir`, as `omvm __worker` receives it.
    pub fn load_dir(dir: &Path) -> Result<Self> {
        let not_vm = || err(format!("{} is not a VM directory", dir.display()));
        let state = dir.parent().ok_or_else(not_vm)?;
        let name = dir.file_name().and_then(|name| name.to_str());
        Self::load(state, name.ok_or_else(not_vm)?)
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn dir(&self) -> PathBuf {
        self.state.join(&self.name)
    }

    /// Read only where needed, so a VM with a broken configuration can still be deleted.
    pub fn config(&self) -> Result<Config> {
        fs::read_to_string(self.dir().join(CONFIG))
            .map_err(Into::into)
            .and_then(|text| Config::parse(&text))
            .map_err(|e| err(format!("read configuration of VM {}: {e}", self.name())))
    }

    pub fn save(&self, config: &Config) -> Result<()> {
        save_config(&self.dir(), config)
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

    /// The VM's lease, or None while a worker holds it.
    pub fn lease(&self, _guard: &LifecycleGuard) -> io::Result<Option<WorkerLease>> {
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
        let key = dir.join(GUEST_CONFIG).join("ssh_host_ed25519_key.pub");
        let key = fs::read_to_string(key)?;
        fs::write(
            dir.join("known_hosts"),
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

    /// Whether `dir` is still this VM's, not that of a deleted VM with the same name.
    pub fn is_dir(&self, dir: &File) -> Result<bool> {
        Ok(file::same(&dir.metadata()?, &fs::metadata(self.dir())?))
    }
}

impl NewVm {
    /// The new VM `name`, checked before any slow preparation. Keep holding the
    /// lifecycle lock until `create`.
    pub fn new(state: &Path, name: &str, _guard: &LifecycleGuard) -> Result<Self> {
        let vm = Vm::named(state, name)?;
        if vm.dir().exists() {
            return Err(err(format!("VM {name} already exists")));
        }
        if vm
            .sockets()
            .iter()
            .any(|path| path.as_os_str().len() > MAX_SOCKET_PATH)
        {
            return Err(err(
                "VM path is too long for its sockets; use a shorter name or OMVM_HOME",
            ));
        }
        Ok(Self { vm })
    }

    pub fn create(
        self,
        config: &Config,
        storage_gib: u32,
        base: Base,
        _guard: &LifecycleGuard,
        shared: &StateGuard,
    ) -> Result<Vm> {
        eprintln!("{}: preparing guest disks", self.vm.name());
        self.publish(shared, |vm, dir| {
            prepare(vm, dir, config, storage_gib, &base, shared)
        })
    }

    /// Makes the VM's directory from the staging directory that `fill` fills.
    pub fn publish(
        self,
        shared: &StateGuard,
        fill: impl FnOnce(&Vm, &Path) -> Result<()>,
    ) -> Result<Vm> {
        let vm = self.vm;
        atomic_dir::publish(&vm.dir(), shared, |dir| fill(&vm, dir))?;
        Ok(vm)
    }
}

/// Fills the staging directory before it becomes `vm.dir()`.
fn prepare(
    vm: &Vm,
    dir: &Path,
    config: &Config,
    storage_gib: u32,
    base: &Base,
    shared: &StateGuard,
) -> Result<()> {
    let state = vm.state();
    let cfg = dir.join(GUEST_CONFIG);
    fs::DirBuilder::new().mode(0o700).create(&cfg)?;
    let client_key = dir.join(CLIENT_KEY);
    let host_key_path = cfg.join("ssh_host_ed25519_key");
    let keygen = |key: &Path| {
        check_command(
            Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(key),
        )
    };
    // Independent processes: running them together takes about a third of the time.
    let prepare = |first: Job, second: Job| {
        run_parallel(&[
            // omvm logs in with its own key so the host agent only signs for guest processes.
            &|| keygen(&client_key),
            &|| keygen(&host_key_path),
            &|| Disk::Storage.create_from_template(state, dir, storage_gib, shared),
            first,
            second,
        ])
    };
    match base {
        Base::Fresh(path, size) => prepare(
            &|| Disk::Overlay.create_from_template(state, dir, *size, shared),
            &|| base::copy(path, dir),
        ),
        Base::Image(image, size) => prepare(&|| base::copy(image, dir), &|| {
            copy_overlay(image, dir)?;
            if let Some(size) = size {
                Disk::Overlay.resize_unpublished(dir, *size)?;
            }
            Ok(())
        }),
    }?;
    fs::rename(client_key.with_extension("pub"), cfg.join("key.pub"))?;
    vm.write_known_hosts(dir)?;
    save_config(dir, config)
}

fn save_config(dir: &Path, config: &Config) -> Result<()> {
    Ok(file::save(&dir.join(CONFIG), &config.text())?)
}

type Job<'a> = &'a (dyn Fn() -> Result<()> + Sync);

/// Runs `jobs` on their own threads and returns the first error.
fn run_parallel(jobs: &[Job]) -> Result<()> {
    parallel::map(jobs, jobs.len(), |job| job().map_err(|e| e.to_string()))
        .into_iter()
        .collect::<std::result::Result<_, _>>()
        .map_err(err)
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
    fs::create_dir(state.join("vm")).unwrap();
    fs::write(state.join("vm").join(CONFIG), "").unwrap();
    Vm::load(&state, "vm").unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_do_not_look_like_a_worker() {
        let vm = scratch("lease");
        fs::create_dir_all(vm.state().join(crate::lock::DIR)).unwrap();
        let guard = crate::lock::lifecycle(vm.state(), vm.name()).unwrap();
        assert!(!vm.running().unwrap());
        assert!(!vm.lease_path().exists());
        // Closing is not enough to unlock: a process that another test is spawning
        // may briefly share the descriptor.
        vm.lease(&guard).unwrap().unwrap().unlock().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| (0..2000).for_each(|_| assert!(!vm.running().unwrap())));
            }
        });
        // A probe delays the lease but does not make it unavailable.
        let probe = File::open(vm.lease_path()).unwrap();
        probe.try_lock_shared().unwrap();
        std::thread::scope(|scope| {
            let lease = scope.spawn(|| vm.lease(&guard).unwrap());
            std::thread::sleep(Duration::from_millis(20));
            probe.unlock().unwrap();
            let lease = lease.join().unwrap().unwrap();
            assert!(vm.running().unwrap());
            assert!(vm.lease(&guard).unwrap().is_none());
            lease.unlock().unwrap();
        });
        assert!(!vm.running().unwrap());
        fs::remove_dir_all(vm.state()).unwrap();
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
        let loaded = Vm::load_dir(&vm.dir()).unwrap();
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
        fs::create_dir(state.join(lock::DIR)).unwrap();
        let guard = lock::lifecycle(state, "vm").unwrap();
        let e = NewVm::new(state, "vm", &guard).err().unwrap();
        assert_eq!(e.to_string(), "VM vm already exists");
        assert!(NewVm::new(state, "../vm", &guard).is_err());
        let other = lock::lifecycle(state, "other").unwrap();
        assert!(NewVm::new(state, "other", &other).is_ok());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn a_recreated_vm_is_not_the_opened_one() {
        let vm = scratch("identity");
        let dir = vm.open_dir().unwrap();
        assert!(vm.is_dir(&dir).unwrap());
        dir.lock().unwrap();
        assert!(vm.provisioning().unwrap());
        atomic_dir::remove(&vm.dir()).unwrap();
        fs::create_dir(vm.dir()).unwrap();
        assert!(!vm.is_dir(&dir).unwrap());
        assert!(!vm.provisioning().unwrap());
        fs::remove_dir_all(vm.state()).unwrap();
    }
}
