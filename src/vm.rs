use crate::{
    Result, VERSION, base,
    config::Config,
    disk::{Disk, check_command, clone_command},
    err,
};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const CONFIG: &str = "config";
const GUEST_CONFIG: &str = "guest-config";
const PROVISIONED: &str = "provisioned";
const SSH_SOCKET: &str = "ssh.sock";
const CONTROL_SOCKET: &str = "ctl.sock";
const ACTION_SOCKET: &str = "action.sock";
/// The longest socket name, whose path length `create` checks.
const FREEZE_SOCKET: &str = "freeze.sock";
const STAGING_PREFIX: &str = ".staging-";
const TRASH_PREFIX: &str = ".trash-";
/// How long to let a `locked` probe finish before trying its lock again.
const PROBE_INTERVAL: Duration = Duration::from_millis(1);
/// macOS limits a Unix socket path to 103 bytes plus the terminating NUL.
const MAX_SOCKET_PATH: usize = 103;

/// Where a new VM's root comes from.
pub enum Base {
    /// The base directory (see `base`) with an empty overlay of this size in GiB.
    Fresh(PathBuf, u32),
    /// A saved image directory (see `image`).
    Image(PathBuf),
}

pub fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
/// Sorted valid names of the entries in `dir` that pass `keep`; none if `dir` is missing.
pub fn names(dir: &Path, keep: impl Fn(&Path) -> bool) -> Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        entries => entries?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string()
            && name_ok(&name)
            && keep(&entry.path())
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}
fn ssh_alias(name: &str) -> String {
    format!("{name}.omvm")
}
fn vm_path(state: &Path, name: &str) -> Result<PathBuf> {
    if !name_ok(name) {
        return Err(err("invalid VM name (use ASCII letters, digits, - and _)"));
    }
    Ok(state.join(name))
}
pub fn state_dir(home: &Path) -> Result<PathBuf> {
    let path = std::env::var_os("OMVM_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share/omvm"));
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700).recursive(true).create(&path)?;
    let meta = fs::metadata(&path)?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(err(
            "OMVM_HOME must be owned by the current user and not writable by others",
        ));
    }
    builder.create(path.join(".locks"))?;
    Ok(path.canonicalize()?)
}
/// Serializes state that VMs share: the base and images.
pub fn state_lock(state: &Path) -> Result<File> {
    lock(&state.join(".locks/.state"))
}
pub fn lifecycle_lock(state: &Path, name: &str) -> Result<File> {
    // Keep the lock inode across VM deletion and re-creation.
    lock(&vm_path(&state.join(".locks"), name)?)
}
/// An exclusive flock on `path`, held until the returned file is closed.
fn lock(path: &Path) -> Result<File> {
    let file = lock_file(path)?;
    file.lock()?;
    Ok(file)
}
fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}
/// Whether another process holds `file`'s exclusive lock. Probes share their lock,
/// so they never mistake each other for a holder.
fn locked(file: &File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => file.unlock().map(|()| false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Whether `dir` is a VM's, even if its configuration is missing or unreadable.
fn is_vm(dir: &Path) -> bool {
    dir.join(CONFIG).exists() || dir.join(GUEST_CONFIG).exists()
}
/// Saved VMs by name.
pub fn list(state: &Path) -> Result<Vec<Vm>> {
    let vm = |name| Vm {
        dir: state.join(name),
    };
    Ok(names(state, is_vm)?.into_iter().map(vm).collect())
}

/// What a worker records in its lease: its PID, then the omvm release it runs.
/// The PID stays first, so any release can kill an older worker.
pub fn lease_text(pid: u32) -> String {
    format!("{pid}\n{VERSION}\n")
}

pub struct Vm {
    pub dir: PathBuf,
}
impl Vm {
    pub fn load(state: &Path, name: &str) -> Result<Self> {
        let dir = vm_path(state, name)?;
        if !is_vm(&dir) {
            return Err(err(format!("VM {name} not found; see omvm list")));
        }
        Ok(Self { dir })
    }
    /// Read only where needed, so a VM with a broken configuration can still be deleted.
    pub fn config(&self) -> Result<Config> {
        fs::read_to_string(self.dir.join(CONFIG))
            .map_err(Into::into)
            .and_then(|text| Config::parse(&text))
            .map_err(|e| err(format!("read configuration of VM {}: {e}", self.name())))
    }
    pub fn create(
        state: &Path,
        name: &str,
        config: &Config,
        storage_gib: u32,
        base: Base,
    ) -> Result<Self> {
        let dest = vm_path(state, name)?;
        if dest.exists() {
            return Err(err(format!("VM {name} already exists")));
        }
        if dest.join(FREEZE_SOCKET).as_os_str().len() > MAX_SOCKET_PATH {
            return Err(err(
                "VM path is too long for its sockets; use a shorter name or OMVM_HOME",
            ));
        }
        eprintln!("{name}: preparing guest disks");
        publish(&dest, |dir| {
            let dir = dir.to_owned();
            Self { dir }.prepare(name, config, storage_gib, base)
        })?;
        Ok(Self { dir: dest })
    }
    fn prepare(&self, name: &str, config: &Config, storage_gib: u32, base: Base) -> Result<()> {
        let cfg = self.guest_config();
        fs::DirBuilder::new().mode(0o700).create(&cfg)?;
        let host_key_path = cfg.join("ssh_host_ed25519_key");
        let keygen = |key: &Path| {
            check_command(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                    .arg(key),
            )
        };
        // Independent processes: running them together takes about a third of the time.
        let mut jobs: Vec<Job> = vec![
            // omvm logs in with its own key so the host agent only signs for guest processes.
            Box::new(|| keygen(&self.client_key())),
            Box::new(|| keygen(&host_key_path)),
            Box::new(|| Disk::Storage.create(&self.dir, storage_gib)),
        ];
        match base {
            Base::Fresh(dir, overlay_gib) => {
                jobs.push(Box::new(move || {
                    Disk::Overlay.create(&self.dir, overlay_gib)
                }));
                jobs.push(Box::new(move || base::copy(&dir, &self.dir)));
            }
            Base::Image(image) => jobs.push(Box::new(move || copy_system(&image, &self.dir))),
        }
        run_parallel(jobs)?;
        fs::rename(self.client_key().with_extension("pub"), cfg.join("key.pub"))?;
        // The host key never changes, so the generated ssh_config can pin it.
        let host_key = fs::read_to_string(host_key_path.with_extension("pub"))?;
        fs::write(
            self.dir.join("known_hosts"),
            format!("{} {}\n", ssh_alias(name), host_key.trim()),
        )?;
        self.save(config)
    }

    pub fn save(&self, config: &Config) -> Result<()> {
        let tmp = self.dir.join("config.new");
        fs::write(&tmp, config.text())?;
        fs::rename(tmp, self.dir.join(CONFIG)).map_err(Into::into)
    }
    pub fn provisioned(&self) -> PathBuf {
        self.dir.join(PROVISIONED)
    }
    pub fn name(&self) -> &str {
        self.dir
            .file_name()
            .and_then(|name| name.to_str())
            .expect("validated VM name")
    }
    pub fn ssh_alias(&self) -> String {
        ssh_alias(self.name())
    }
    pub fn client_key(&self) -> PathBuf {
        self.dir.join("id_ed25519")
    }
    pub fn guest_config(&self) -> PathBuf {
        self.dir.join(GUEST_CONFIG)
    }
    /// Host end of the guest's sshd, created by the worker.
    pub fn ssh_socket(&self) -> PathBuf {
        self.dir.join(SSH_SOCKET)
    }
    /// Host end of the guest's stop requests, created by the worker.
    pub fn control_socket(&self) -> PathBuf {
        self.dir.join(CONTROL_SOCKET)
    }
    /// Host end of the guest's overlay disk freezes, created by the worker.
    pub fn freeze_socket(&self) -> PathBuf {
        self.dir.join(FREEZE_SOCKET)
    }
    /// Where the worker takes the guest's host action requests.
    pub fn action_socket(&self) -> PathBuf {
        self.dir.join(ACTION_SOCKET)
    }
    /// Exists if the latest start was a rescue.
    pub fn rescue(&self) -> PathBuf {
        self.dir.join("rescue")
    }
    /// Locked by the worker for its whole life; holds the worker's PID.
    pub fn lease_path(&self) -> PathBuf {
        self.dir.join("lease")
    }
    /// The VM's lease, or None while a worker holds it. The caller holds the lifecycle lock.
    pub fn lease(&self) -> io::Result<Option<File>> {
        let file = lock_file(&self.lease_path())?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::WouldBlock) if locked(&file)? => return Ok(None),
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
    /// Whether the running worker is from this release. Another release's guest
    /// bootstrap may speak another protocol, except for stop requests.
    pub fn worker_is_current(&self) -> Result<bool> {
        Ok(fs::read_to_string(self.lease_path())?.lines().nth(1) == Some(VERSION))
    }
    pub fn running(&self) -> Result<bool> {
        match File::open(self.lease_path()) {
            Ok(lease) => Ok(locked(&lease)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
    /// The VM directory itself, which is locked while init.sh runs.
    pub fn open_dir(&self) -> io::Result<File> {
        File::open(&self.dir)
    }
    pub fn provisioning(&self) -> Result<bool> {
        Ok(locked(&self.open_dir()?)?)
    }
    /// Whether `dir` is still this VM's, not that of a deleted VM with the same name.
    pub fn is_dir(&self, dir: &File) -> Result<bool> {
        let (opened, current) = (dir.metadata()?, fs::metadata(&self.dir)?);
        Ok((opened.dev(), opened.ino()) == (current.dev(), current.ino()))
    }
}

type Job<'a> = Box<dyn FnOnce() -> Result<()> + Send + 'a>;

/// Runs `jobs` on their own threads and returns the first error.
fn run_parallel(jobs: Vec<Job>) -> Result<()> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .into_iter()
            .map(|job| scope.spawn(|| job().map_err(|e| e.to_string())))
            .collect();
        handles
            .into_iter()
            .try_for_each(|handle| handle.join().expect("preparation job panicked"))
    })
    .map_err(err)
}

/// Copy the base, its overlay, and the provisioning marker between VM and image directories.
fn copy_system(from: &Path, to: &Path) -> Result<()> {
    base::copy(from, to)?;
    copy_overlay(from, to)
}

/// Copy the overlay and the provisioning marker.
pub fn copy_overlay(from: &Path, to: &Path) -> Result<()> {
    let mut copy = clone_command();
    copy.arg(Disk::Overlay.path(from));
    let marker = from.join(PROVISIONED);
    if marker.is_file() {
        copy.arg(marker);
    }
    check_command(copy.arg(to))
}

/// Fills a private directory and renames it to `dest`, which is therefore never partial.
/// The caller holds the state lock.
pub fn publish(dest: &Path, fill: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    sweep(dest.parent().expect("published directories have a parent"));
    let staged = dest.with_file_name(format!("{STAGING_PREFIX}{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&staged)?;
    let result = fill(&staged).and_then(|()| fs::rename(&staged, dest).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    result
}

/// Deletes `dir` after renaming it away, so an interruption never leaves it partial.
pub fn remove_dir(dir: &Path) -> Result<()> {
    let trash = dir.with_file_name(format!("{TRASH_PREFIX}{}", std::process::id()));
    // Left by an earlier process with this PID.
    remove_dir_if_exists(&trash)?;
    fs::rename(dir, &trash)?;
    // A concurrent sweep may delete it first.
    remove_dir_if_exists(&trash).map_err(Into::into)
}

/// Deletes what interrupted commands left in `parent`. The state lock keeps staging
/// directories that are still in use out of sight; trash is never needed again.
fn sweep(parent: &Path) {
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Best effort: the next sweep tries again.
        if name.starts_with(STAGING_PREFIX) || name.starts_with(TRASH_PREFIX) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn remove_dir_if_exists(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// A directory named after `name` and the test process.
#[cfg(test)]
pub fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omvm-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_vm_names_are_safe_path_components() {
        assert!(!name_ok("../foo"));
        assert!(!name_ok(""));
        assert!(name_ok("my-vm_1"));
    }

    #[test]
    fn probes_do_not_look_like_a_worker() {
        let vm = Vm {
            dir: scratch("lease"),
        };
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
        fs::remove_dir_all(&vm.dir).unwrap();
    }

    #[test]
    fn a_recreated_vm_is_not_the_opened_one() {
        let vm = Vm {
            dir: scratch("identity"),
        };
        let dir = vm.open_dir().unwrap();
        assert!(vm.is_dir(&dir).unwrap());
        dir.lock().unwrap();
        assert!(vm.provisioning().unwrap());
        remove_dir(&vm.dir).unwrap();
        fs::create_dir(&vm.dir).unwrap();
        assert!(!vm.is_dir(&dir).unwrap());
        assert!(!vm.provisioning().unwrap());
        fs::remove_dir_all(&vm.dir).unwrap();
    }

    #[test]
    fn interrupted_leftovers_are_replaced_and_swept() {
        let state = scratch("sweep");
        let own = std::process::id().to_string();
        for name in [".staging-1", ".trash-1", &format!(".trash-{own}"), "vm"] {
            fs::create_dir(state.join(name)).unwrap();
            fs::write(state.join(name).join("file"), "").unwrap();
        }
        remove_dir(&state.join("vm")).unwrap();
        assert!(!state.join("vm").exists());
        fs::create_dir(state.join(format!(".staging-{own}"))).unwrap();
        publish(&state.join("new"), |_| Ok(())).unwrap();
        let left: Vec<_> = fs::read_dir(&state)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["new"]);
        fs::remove_dir_all(&state).unwrap();
    }
}
