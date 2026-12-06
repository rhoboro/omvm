#[cfg_attr(target_os = "linux", path = "pin/linux.rs")]
#[cfg_attr(target_os = "macos", path = "pin/macos.rs")]
mod pin;

use crate::{
    Result, VERSION, err, guest, guest_script, lock, remove_file_if_exists, ssh, sys,
    vm::{Vm, WorkerLease},
    vmm,
};
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Includes stop.d hooks; Docker may take several seconds.
const STOP_TIMEOUT: Duration = Duration::from_secs(55);
const STOP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Freezing writes out the guest's dirty pages first.
const FREEZE_TIMEOUT: Duration = Duration::from_secs(60);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);
/// How often omvm checks a guest or worker it waits for.
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const SSH_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
/// The guest's console of the latest boot.
pub const CONSOLE: &str = "console.log";

fn launch(vm: &Vm, lease: &WorkerLease, rescue: bool, config_dir: &Path) -> Result<Child> {
    if !rescue && vm.config()?.ssh_agent {
        ssh::require_agent_keys()?;
    }
    // Remove sockets left by the previous boot before starting the worker.
    remove_file_if_exists(&vm.ssh_socket())?;
    remove_file_if_exists(&vm.control_socket())?;
    remove_file_if_exists(&vm.freeze_socket())?;
    remove_file_if_exists(&vm.action_socket())?;
    remove_file_if_exists(&vm.action_control_socket())?;
    remove_file_if_exists(&vm.network_socket())?;
    if rescue {
        File::create(vm.rescue())?;
    } else {
        remove_file_if_exists(&vm.rescue())?;
    }
    ssh::write_config(vm, config_dir)?;
    let fd = lease.prepare_worker_fd()?;
    let log_file = File::create(vm.dir().join(CONSOLE))?;
    let mut worker = vmm::command(&link_executable(vm)?, "__worker", &vm.dir());
    worker
        .arg(fd.to_string())
        .arg(config_dir)
        .stdin(Stdio::null())
        .stdout(log_file.try_clone()?)
        .stderr(log_file);
    // SAFETY: only async-signal-safe libc calls are made between fork and exec.
    // Clear CLOEXEC in the child only, so unrelated commands cannot inherit the lease.
    unsafe {
        worker.pre_exec(move || {
            if libc::setsid() < 0 || libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(worker.spawn()?)
}

/// Links this binary into the VM directory for the worker and its action helpers,
/// so replacing or removing the installed binary does not affect a running VM.
/// A hard link keeps the file macOS has already verified; a fresh copy delays each
/// start by about 50 ms. Copies where linking is not allowed, as across volumes.
/// An existing link to the same file is kept: macOS can take about 20 ms on the first
/// exec through a new link. The old file is unlinked, not overwritten, in case a
/// process still maps it.
fn link_executable(vm: &Vm) -> Result<PathBuf> {
    let path = vm.executable();
    let installed = std::env::current_exe()?.canonicalize()?;
    if is_same_file(&installed, &path)? {
        return Ok(path);
    }
    remove_file_if_exists(&path)?;
    if fs::hard_link(&installed, &path).is_err() {
        fs::copy(&installed, &path).map_err(|e| {
            err(format!(
                "copy {} to {}: {e}",
                installed.display(),
                path.display()
            ))
        })?;
    }
    Ok(path)
}

fn is_same_file(a: &Path, b: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let a = fs::metadata(a)?;
    match fs::metadata(b) {
        Ok(b) => Ok(a.dev() == b.dev() && a.ino() == b.ino()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The worker owns the VM lease after spawn.
/// With `rescue`, boots the pristine base with the VM's system at /rescue.
pub fn start(vm: &Vm, rescue: bool, config_dir: &Path, guard: &lock::LifecycleGuard) -> Result<()> {
    // Drop the parent's lease before checking whether the worker is still alive.
    let new_worker = match vm.lease(guard)? {
        Some(lease) => Some(launch(vm, &lease, rescue, config_dir)?),
        None if rescue => {
            return Err(err("stop the VM before starting it in rescue mode"));
        }
        None if vm.rescue().exists() => {
            return Err(err("VM is in rescue mode; stop it first"));
        }
        None => None,
    };
    if new_worker.is_none() && !vm.worker_is_current()? {
        let name = vm.name();
        eprintln!(
            "{name}: running another omvm release; restart it to use {VERSION} (omvm stop {name} && omvm start {name})"
        );
    }
    let console = vm.dir().join(CONSOLE);
    eprintln!(
        "{}: {} up to {}s for SSH (log: {})",
        vm.name(),
        if new_worker.is_some() {
            "booting, waiting"
        } else {
            "waiting"
        },
        START_TIMEOUT.as_secs(),
        console.display()
    );
    let mut progress = Progress::open(vm, new_worker.is_some());
    if let Err(e) = wait_for_ssh(vm, &mut progress) {
        if let Some(mut worker) = new_worker {
            let _ = worker.kill();
            let _ = worker.wait();
        }
        return Err(err(format!("{e}; see {}", console.display())));
    }
    Ok(())
}

/// Runs `init` in a new VM once; a failure keeps the VM running for a retry.
/// Hands off from the lifecycle lock to the directory lock before running `init`.
pub fn provision(state: &Path, vm: &Vm, init: &str, guard: lock::LifecycleGuard) -> Result<()> {
    if vm.provisioned().is_file() {
        return Ok(());
    }
    if init.trim().is_empty() {
        File::create(vm.provisioned())?;
        return Ok(());
    }
    let dir = vm.open_dir()?;
    let guard = claim_provision_lock(state, vm, &dir, guard)?;
    if !vm.is_dir(&dir)? {
        return Err(err("VM was deleted during guest setup"));
    }
    // Another start may have finished meanwhile.
    if vm.provisioned().is_file() {
        return Ok(());
    }
    drop(guard);
    eprintln!("{}: running init.sh", vm.name());
    // No time limit: init.sh may install a lot. ServerAlive detects a dead guest.
    let status = guest_script::command(vm, init, &[], false)
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(err(format!("guest setup exited with {status}")));
    }
    let _guard = lock::lifecycle(state, vm.name())?;
    if !vm.is_dir(&dir)? {
        return Err(err("VM was deleted during guest setup"));
    }
    File::create(vm.provisioned())?;
    Ok(())
}

/// Returns with both locks held. Wait for a previous provisioner only after
/// releasing lifecycle, then reacquire lifecycle before starting the script.
fn claim_provision_lock(
    state: &Path,
    vm: &Vm,
    dir: &File,
    guard: lock::LifecycleGuard,
) -> Result<lock::LifecycleGuard> {
    match dir.try_lock() {
        Ok(()) => Ok(guard),
        Err(TryLockError::Error(e)) => Err(e.into()),
        Err(TryLockError::WouldBlock) => {
            drop(guard);
            dir.lock()?;
            lock::lifecycle(state, vm.name())
        }
    }
}

fn wait_for_ssh(vm: &Vm, progress: &mut Progress) -> Result<()> {
    poll_until(START_TIMEOUT, "timed out waiting for guest SSH", || {
        progress.echo(vm.name());
        if !vm.running()? {
            return Err(err("VM worker exited during startup"));
        }
        // Readiness checks only the banner; authentication happens on login.
        Ok(greets(&vm.ssh_socket(), b"SSH-", SSH_PROBE_TIMEOUT))
    })
}

/// Echoes the guest bootstrap's `omvm-init: ` lines from the console log while
/// the host waits, so a slow first boot shows what it is doing.
struct Progress {
    log: Option<File>,
    pending: Vec<u8>,
}

impl Progress {
    /// Without `from_start`, skips earlier lines. If the log is unavailable, emits nothing.
    fn open(vm: &Vm, from_start: bool) -> Self {
        let log = File::open(vm.dir().join(CONSOLE))
            .and_then(|mut log| {
                if !from_start {
                    log.seek(SeekFrom::End(0))?;
                }
                Ok(log)
            })
            .ok();
        Self {
            log,
            pending: Vec::new(),
        }
    }

    fn echo(&mut self, name: &str) {
        for text in self.read() {
            eprintln!("{name}: {text}");
        }
    }

    /// The complete `omvm-init: ` lines logged since the last read, without the prefix.
    fn read(&mut self) -> Vec<String> {
        let Some(log) = &mut self.log else {
            return Vec::new();
        };
        let mut lines = vec![];
        // Progress is best effort; the log stays available on disk.
        if log.read_to_end(&mut self.pending).is_err() {
            return lines;
        }
        let Some(end) = self.pending.iter().rposition(|&b| b == b'\n') else {
            return lines;
        };
        for line in self.pending[..=end].split_inclusive(|&b| b == b'\n') {
            if let Some(text) = String::from_utf8_lossy(line)
                .trim_end()
                .strip_prefix(guest::INIT_PROGRESS)
            {
                lines.push(text.to_owned());
            }
        }
        self.pending.drain(..=end);
        lines
    }
}

/// Whether the guest sends `greeting` first. Until it listens, the socket is missing
/// or the connection closes at once.
fn greets<const N: usize>(socket: &Path, greeting: &[u8; N], timeout: Duration) -> bool {
    UnixStream::connect(socket).is_ok_and(|stream| receives(&stream, greeting, timeout))
}

pub fn stop(vm: &Vm, force: bool, guard: &lock::LifecycleGuard) -> Result<()> {
    if !vm.running()? {
        return vmm::wait_for_nat(&vm.dir());
    }
    if !force && vm.provisioning()? {
        return Err(err(
            "init.sh is running; wait for it or use stop -f to interrupt it",
        ));
    }
    let result = shut_down(vm);
    if result.is_ok() || !vm.running()? {
        return vmm::wait_for_nat(&vm.dir());
    }
    if !force {
        return result.map_err(|e| err(format!("{e}; use stop -f as a last resort")));
    }
    kill(vm, guard)
}

/// Asks the guest's bootstrap to power off and waits for it.
/// It needs neither sshd nor the user's root.
fn shut_down(vm: &Vm) -> Result<()> {
    let mut progress = Progress::open(vm, false);
    let refused = "the guest did not accept the stop request";
    poll_until(STOP_REQUEST_TIMEOUT, refused, || {
        // The guest may have stopped, or not be listening yet.
        let accepted = greets(
            &vm.control_socket(),
            guest::STOP_ACCEPTED,
            STOP_REQUEST_TIMEOUT,
        );
        Ok(accepted || !vm.running()?)
    })?;
    let secs = STOP_TIMEOUT.as_secs();
    let still_running = format!("VM is still running {secs}s after the stop request");
    poll_until(STOP_TIMEOUT, &still_running, || {
        // stop.d hooks that fail.
        progress.echo(vm.name());
        Ok(!vm.running()?)
    })
}

/// Runs `copy` while the running guest's overlay disk is frozen, so it sees a clean
/// filesystem. The guest thaws once told to or once the connection closes, so a
/// failure or a killed omvm never leaves the guest frozen.
pub fn while_frozen(
    vm: &Vm,
    _guard: &lock::LifecycleGuard,
    copy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let console = vm.dir().join(CONSOLE);
    let not_frozen = || {
        err(format!(
            "the guest could not freeze its disk; see {}",
            console.display()
        ))
    };
    let mut stream = UnixStream::connect(vm.freeze_socket()).map_err(|_| not_frozen())?;
    if !receives(&stream, guest::FROZEN, FREEZE_TIMEOUT) {
        return Err(not_frozen());
    }
    let copied = copy();
    let thawed =
        stream.write_all(guest::THAW).is_ok() && receives(&stream, guest::THAWED, FREEZE_TIMEOUT);
    copied?;
    if !thawed {
        return Err(err(format!(
            "the guest did not confirm that its disk was thawed; see {}",
            console.display()
        )));
    }
    Ok(())
}

fn receives<const N: usize>(
    mut stream: &UnixStream,
    expected: &[u8; N],
    timeout: Duration,
) -> bool {
    let mut received = [0; N];
    sys::set_read_timeout(stream, timeout).is_ok()
        && stream.read_exact(&mut received).is_ok()
        && &received == expected
}

/// Stops the worker without waiting for the guest.
pub fn kill(vm: &Vm, _guard: &lock::LifecycleGuard) -> Result<()> {
    // Pin, then check the lease, as docs/implementation.md#locking explains.
    let worker = pin::Process::pin(vm.worker_pid()?, &vm.lease_path());
    if vm.running()? {
        worker?.kill()?;
    }
    let held = "VM worker did not release its disks after forced stop";
    poll_until(KILL_TIMEOUT, held, || Ok(!vm.running()?))?;
    vmm::wait_for_nat(&vm.dir())
}

/// Polls until `ready`, failing with `timed_out` after `timeout`.
pub fn poll_until(
    timeout: Duration,
    timed_out: &str,
    mut ready: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if ready()? {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(err(timed_out));
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scratch, vm};
    use std::fs::{self, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::process::Command;
    use std::thread::JoinHandle;

    const LONG: Duration = Duration::from_secs(60);

    /// A VM directory with an empty console log and the lease of a worker from this release.
    fn vm(name: &str) -> Vm {
        let vm = vm::scratch(name);
        File::create(vm.dir().join(CONSOLE)).unwrap();
        fs::write(vm.lease_path(), vm::lease_text(2)).unwrap();
        vm
    }

    /// The lifecycle lock of `vm`.
    fn lifecycle_lock(vm: &Vm) -> lock::LifecycleGuard {
        fs::create_dir_all(vm.state().join(lock::DIR)).unwrap();
        lock::lifecycle(vm.state(), vm.name()).unwrap()
    }

    #[test]
    fn polling_ends_at_a_result_an_error_or_the_deadline() {
        let mut calls = 0;
        poll_until(LONG, "late", || {
            calls += 1;
            Ok(calls == 3)
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert!(poll_until(LONG, "late", || Err(err("x"))).is_err());
        let late = poll_until(Duration::ZERO, "late", || Ok(false)).unwrap_err();
        assert_eq!(late.to_string(), "late");
    }

    #[test]
    fn only_the_expected_greeting_counts() {
        let dir = scratch("greets");
        let socket = dir.join("s.sock");
        assert!(!greets(&socket, b"ok\n", LONG));
        let listener = UnixListener::bind(&socket).unwrap();
        let guest = thread::spawn(move || {
            for reply in [&b"ok\n"[..], b"no\n", b"o", b""] {
                listener.accept().unwrap().0.write_all(reply).unwrap();
            }
        });
        let answers: Vec<_> = (0..4).map(|_| greets(&socket, b"ok\n", LONG)).collect();
        assert_eq!(answers, [true, false, false, false]);
        guest.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn is_same_file_matches_only_links_to_the_file() {
        let dir = crate::scratch("same-file");
        let (file, link, copy) = (dir.join("file"), dir.join("link"), dir.join("copy"));
        fs::write(&file, "omvm").unwrap();
        fs::hard_link(&file, &link).unwrap();
        fs::copy(&file, &copy).unwrap();
        assert!(is_same_file(&file, &link).unwrap());
        assert!(!is_same_file(&file, &copy).unwrap());
        assert!(!is_same_file(&file, &dir.join("missing")).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn progress_shows_complete_bootstrap_lines_once() {
        let vm = vm("progress");
        let log = vm.dir().join(CONSOLE);
        fs::write(&log, "omvm-init: earlier\n").unwrap();
        let mut from_start = Progress::open(&vm, true);
        let mut running = Progress::open(&vm, false);
        let mut append = OpenOptions::new().append(true).open(&log).unwrap();
        append
            .write_all(b"[ 0.1] kernel\nomvm-init: mounting\nomvm-init: half")
            .unwrap();
        assert_eq!(from_start.read(), ["earlier", "mounting"]);
        assert_eq!(running.read(), ["mounting"]);
        assert!(running.read().is_empty());
        append.write_all(b" done\n").unwrap();
        assert_eq!(running.read(), ["half done"]);
        fs::remove_dir_all(vm.state()).unwrap();
    }

    /// A stand-in for `omvm __worker VM_DIR LEASE_FD CONFIG_DIR` that inherits `fd`
    /// and exits once its stdin closes.
    fn fake_worker(dir: &Path, fd: std::os::fd::RawFd) -> Child {
        fs::write(dir.join("__worker"), "read -r ignored || true\n").unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(dir)
            .arg("__worker")
            .arg(dir)
            .arg(fd.to_string())
            .arg(dir)
            .stdin(Stdio::piped());
        // SAFETY: fcntl is async-signal-safe and affects only the child's FD.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().unwrap()
    }

    #[test]
    fn force_stop_signals_only_a_worker_that_holds_the_lease() {
        use std::os::unix::fs::FileExt;
        use std::os::unix::process::ExitStatusExt;
        for holds_lease in [false, true] {
            let real = vm::scratch("worker-lease");
            let dir = real.dir();
            // Stop through another path to the VM, as a bind mount gives.
            std::os::unix::fs::symlink(&dir, real.state().join("link")).unwrap();
            let vm = Vm::load(real.state(), "link").unwrap();
            let lease = lock::open(&dir.join("lease")).unwrap();
            if holds_lease {
                lease.lock().unwrap();
            }
            let mut worker = fake_worker(&dir, lease.as_raw_fd());
            lease
                .write_all_at(vm::lease_text(worker.id()).as_bytes(), 0)
                .unwrap();
            // The worker alone holds the lock.
            drop(lease);
            let result = kill(&vm, &lifecycle_lock(&vm));
            drop(worker.stdin.take());
            let status = worker.wait().unwrap();
            fs::remove_dir_all(vm.state()).unwrap();
            result.unwrap();
            if holds_lease {
                assert_eq!(status.signal(), Some(libc::SIGKILL));
            } else {
                assert!(status.success());
            }
        }
    }

    /// As when the lease's PID names another process in this /proc's namespace.
    #[cfg(target_os = "linux")]
    #[test]
    fn force_stop_refuses_a_process_that_is_not_the_worker() {
        use std::os::unix::fs::FileExt;
        let vm = vm::scratch("foreign-pid");
        let lease = lock::open(&vm.lease_path()).unwrap();
        lease.lock().unwrap();
        let guard = lifecycle_lock(&vm);
        let other_file = File::create(vm.dir().join("other")).unwrap();
        let plain = Command::new("/bin/sh")
            .args(["-c", "read -r ignored || true"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        // A worker's command line, but its descriptor is not the lease.
        let other_worker = fake_worker(&vm.dir(), other_file.as_raw_fd());
        for mut other in [plain, other_worker] {
            lease
                .write_all_at(vm::lease_text(other.id()).as_bytes(), 0)
                .unwrap();
            let result = kill(&vm, &guard);
            drop(other.stdin.take());
            let status = other.wait().unwrap();
            assert!(result.is_err());
            assert!(status.success());
        }
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn provisioning_hands_off_locks_without_blocking_lifecycle() {
        let vm = vm::scratch("provision-lock");
        let state = vm.state();
        fs::create_dir(state.join(lock::DIR)).unwrap();
        let dir = vm.open_dir().unwrap();
        let guard = lock::lifecycle(state, vm.name()).unwrap();
        let guard = claim_provision_lock(state, &vm, &dir, guard).unwrap();
        drop(guard);
        let guard = lock::lifecycle(state, vm.name()).unwrap();
        assert!(vm.provisioning().unwrap());

        thread::scope(|scope| {
            let next = scope.spawn(|| {
                let dir = vm.open_dir().unwrap();
                let guard = claim_provision_lock(state, &vm, &dir, guard).unwrap();
                (guard, dir)
            });
            let lifecycle = lock::open(&state.join(lock::DIR).join(vm.name())).unwrap();
            let released = poll_until(Duration::from_secs(2), "lifecycle still locked", || {
                Ok(!lock::held(&lifecycle)?)
            });
            drop(dir);
            released.unwrap();
            let (_guard, _dir) = next.join().unwrap();
            assert!(vm.provisioning().unwrap());
        });
        fs::remove_dir_all(state).unwrap();
    }

    /// Plays `omvm-init`'s side of a freeze with the replies `frozen` and `thawed`.
    /// Returns the host's thaw request.
    fn guest_freezer(
        socket: PathBuf,
        frozen: &'static [u8],
        thawed: &'static [u8],
    ) -> JoinHandle<Vec<u8>> {
        let listener = UnixListener::bind(socket).unwrap();
        thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            stream.write_all(frozen).unwrap();
            if frozen != guest::FROZEN {
                return vec![];
            }
            let mut request = [0];
            let n = stream.read(&mut request).unwrap();
            stream.write_all(thawed).unwrap();
            request[..n].to_vec()
        })
    }

    #[test]
    fn copies_run_between_freeze_and_thaw() {
        let vm = vm("frozen");
        let bootstrap = guest_freezer(vm.freeze_socket(), guest::FROZEN, guest::THAWED);
        let mut copied = false;
        while_frozen(&vm, &lifecycle_lock(&vm), || {
            copied = true;
            Ok(())
        })
        .unwrap();
        assert!(copied);
        assert_eq!(bootstrap.join().unwrap(), b"\n");
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn failed_copies_still_thaw() {
        let vm = vm("copy-fails");
        let bootstrap = guest_freezer(vm.freeze_socket(), guest::FROZEN, guest::THAWED);
        let e = while_frozen(&vm, &lifecycle_lock(&vm), || Err(err("copy failed"))).unwrap_err();
        assert_eq!(e.to_string(), "copy failed");
        assert_eq!(bootstrap.join().unwrap(), b"\n");
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn nothing_is_copied_unless_the_guest_freezes_and_thaws() {
        let vm = vm("not-frozen");
        let copy = || -> Result<()> { panic!("copied without a freeze") };
        let e = while_frozen(&vm, &lifecycle_lock(&vm), copy).unwrap_err();
        assert!(e.to_string().contains("could not freeze"), "{e}");

        let bootstrap = guest_freezer(vm.freeze_socket(), b"fsfreeze: failed\n", b"");
        let e = while_frozen(&vm, &lifecycle_lock(&vm), copy).unwrap_err();
        assert!(e.to_string().contains("could not freeze"), "{e}");
        bootstrap.join().unwrap();

        fs::remove_file(vm.freeze_socket()).unwrap();
        let bootstrap = guest_freezer(vm.freeze_socket(), guest::FROZEN, b"");
        let e = while_frozen(&vm, &lifecycle_lock(&vm), || Ok(())).unwrap_err();
        assert!(e.to_string().contains("did not confirm"), "{e}");
        bootstrap.join().unwrap();
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn stop_leaves_init_sh_alone_without_force() {
        let vm = vm("stop");
        let guard = lifecycle_lock(&vm);
        // Nothing to stop.
        stop(&vm, false, &guard).unwrap();
        let worker = vm.lease(&guard).unwrap().unwrap();
        let init = vm.open_dir().unwrap();
        init.lock().unwrap();
        let e = stop(&vm, false, &guard).unwrap_err();
        assert!(e.to_string().starts_with("init.sh is running"), "{e}");
        assert!(vm.running().unwrap());
        worker.unlock().unwrap();
        init.unlock().unwrap();
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn shutdown_waits_for_the_worker_even_without_a_console_log() {
        let vm = vm("shutdown");
        let guard = lifecycle_lock(&vm);
        // Nothing to ask a stopped VM.
        shut_down(&vm).unwrap();
        fs::remove_file(vm.dir().join(CONSOLE)).unwrap();

        let worker = vm.lease(&guard).unwrap().unwrap();
        let listener = UnixListener::bind(vm.control_socket()).unwrap();
        let bootstrap = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(guest::STOP_ACCEPTED).unwrap();
            // Powering off ends the worker. Unlocked rather than closed: a process that
            // another test is spawning may briefly share the descriptor.
            worker.unlock().unwrap();
        });
        stop(&vm, false, &guard).unwrap();
        bootstrap.join().unwrap();
        assert!(!vm.running().unwrap());
        fs::remove_dir_all(vm.state()).unwrap();
    }
}
