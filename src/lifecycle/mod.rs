mod binary;
pub use binary::sweep_stale_binaries;

use crate::{
    Result, VERSION, err, file, guest, guest_script, lock, network, ssh, sys,
    vm::{self, Vm, WorkerLease},
    vmm, wait,
};
use std::fs::{File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::Duration;

/// Includes stop.d hooks; Docker may take several seconds.
const STOP_TIMEOUT: Duration = Duration::from_secs(55);
const STOP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Freezing writes out the guest's dirty pages first.
const FREEZE_TIMEOUT: Duration = Duration::from_secs(60);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);
/// How long each poll waits for a greeting from the guest.
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);

/// Returns the worker and the lock that keeps its binary until it takes its own.
fn launch(vm: &Vm, lease: &WorkerLease, rescue: bool, config_dir: &Path) -> Result<(Child, File)> {
    if !rescue && vm.config()?.ssh_agent {
        ssh::require_agent_keys()?;
    }
    // Remove sockets left by the previous boot before starting the worker.
    for socket in vm.sockets() {
        file::remove_if_exists(&socket)?;
    }
    // The worker's binary before `<state>/.bin/` (see link_executable).
    file::remove_if_exists(&vm.dir().join("omvm"))?;
    if rescue {
        File::create(vm.rescue())?;
    } else {
        file::remove_if_exists(&vm.rescue())?;
    }
    ssh::write_config(vm, &vm.dir(), config_dir)?;
    let fd = lease.prepare_worker_fd()?;
    let log_file = File::create(vm.console_log())?;
    let (executable, binary) = binary::link_executable(vm)?;
    let mut worker = vmm::command(&executable, "__worker", &vm.dir());
    worker
        .arg(fd.to_string())
        .arg(config_dir)
        .stdin(Stdio::null())
        .stdout(log_file.try_clone()?)
        .stderr(log_file);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        worker.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Unrelated commands cannot inherit the lease.
    sys::inherit_fd(&mut worker, fd);
    Ok((worker.spawn()?, binary))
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
    let booting = new_worker.is_some();
    if !booting && !vm.worker_is_current()? {
        let name = vm.name();
        eprintln!(
            "{name}: running another omvm release; restart it to use {VERSION} (omvm stop {name} && omvm start {name})"
        );
    }
    let console = vm.console_log();
    let boot = if booting { "booting, " } else { "" };
    eprintln!(
        "{}: {boot}waiting up to {}s for SSH (log: {})",
        vm.name(),
        vm::START_TIMEOUT.as_secs(),
        console.display()
    );
    let mut progress = Progress::open(vm, booting);
    if let Err(e) = wait_for_ssh(vm, &mut progress) {
        if let Some((mut worker, _binary)) = new_worker {
            let _ = worker.kill();
            let _ = worker.wait();
            // The worker may have logged its error after the last SSH probe.
            progress.echo(vm.name());
        } else if !vm.running()? {
            // It was stopping by itself, such as after SIGTERM to its worker.
            return start(vm, rescue, config_dir, guard);
        }
        return Err(err(format!("{e}; see {}", console.display())));
    }
    if booting && !rescue {
        network::sync::record_boot(vm, guard);
    }
    Ok(())
}

/// The right to run `init.sh` in a VM, held as the lock on its directory.
pub struct Provision<'a> {
    vm: &'a Vm,
    init: &'a str,
    dir: File,
    worker: libc::pid_t,
}

/// Starts the VM and hands off to the directory lock, which `stop` and `image
/// create` respect, and returns it if `init` has yet to run in the VM. The lifecycle
/// lock is released on return either way.
pub fn start_and_claim<'a>(
    vm: &'a Vm,
    config_dir: &Path,
    init: &'a str,
    guard: lock::LifecycleGuard,
) -> Result<Option<Provision<'a>>> {
    start(vm, false, config_dir, &guard)?;
    if vm.provisioned().is_file() {
        return Ok(None);
    }
    if init.trim().is_empty() {
        File::create(vm.provisioned())?;
        return Ok(None);
    }
    let dir = vm.open_dir()?;
    let worker = vm.worker_pid()?;
    let _guard = claim_provision_lock(vm, &dir, guard)?;
    if !vm.is_dir(&dir)? {
        return Err(err("VM was deleted during guest setup"));
    }
    // Another start may have finished meanwhile.
    if vm.provisioned().is_file() {
        return Ok(None);
    }
    Ok(Some(Provision {
        vm,
        init,
        dir,
        worker,
    }))
}

impl Provision<'_> {
    /// Runs `init`; a failure keeps the VM running for a retry.
    pub fn run(self) -> Result<()> {
        let vm = self.vm;
        eprintln!("{}: running init.sh", vm.name());
        // No time limit: init.sh may install a lot. ServerAlive detects a dead guest.
        let status = guest_script::provision_command(vm, self.worker, self.init)?
            .stdin(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(err(format!("guest setup exited with {status}")));
        }
        let _guard = lock::lifecycle(vm.state(), vm.name())?;
        if !vm.is_dir(&self.dir)? {
            return Err(err("VM was deleted during guest setup"));
        }
        File::create(vm.provisioned())?;
        Ok(())
    }
}

/// Returns with both locks held. Wait for a previous provisioner only after
/// releasing lifecycle, then reacquire lifecycle before starting the script.
fn claim_provision_lock(
    vm: &Vm,
    dir: &File,
    guard: lock::LifecycleGuard,
) -> Result<lock::LifecycleGuard> {
    match dir.try_lock() {
        Ok(()) => Ok(guard),
        Err(TryLockError::Error(e)) => Err(e.into()),
        Err(TryLockError::WouldBlock) => {
            drop(guard);
            eprintln!("{}: waiting for init.sh to finish", vm.name());
            dir.lock()?;
            lock::lifecycle(vm.state(), vm.name())
        }
    }
}

fn wait_for_ssh(vm: &Vm, progress: &mut Progress) -> Result<()> {
    let socket = vm.ssh_socket();
    let mut probe = Probe::default();
    wait::until(vm::START_TIMEOUT, "timed out waiting for guest SSH", || {
        progress.echo(vm.name());
        if !vm.running()? {
            return Err(err("VM worker exited during startup"));
        }
        // Readiness checks only the banner; authentication happens on login.
        Ok(probe.greeted(&socket, b"SSH-", PROBE_TIMEOUT))
    })
}

/// A connection kept open across polls until the greeting arrives. Until the guest
/// listens, the socket is missing or the connection closes at once. The guest's SSH relay
/// retries sshd for each connection, so one connection keeps one retrying relay.
#[derive(Default)]
struct Probe {
    stream: Option<UnixStream>,
    matched: usize,
}

impl Probe {
    /// Waits up to `timeout` for the rest of `greeting`, connecting first if needed.
    /// A refused, closed, or wrong greeting is retried on a new connection next time.
    fn greeted<const N: usize>(
        &mut self,
        socket: &Path,
        greeting: &[u8; N],
        timeout: Duration,
    ) -> bool {
        use io::ErrorKind::{TimedOut, WouldBlock};
        if self.stream.is_none() {
            self.stream = UnixStream::connect(socket).ok();
            self.matched = 0;
        }
        let Some(mut stream) = self.stream.as_ref() else {
            return false;
        };
        let remaining = &greeting[self.matched..];
        let mut buf = [0; N];
        let read = sys::set_read_timeout(stream, timeout)
            .and_then(|()| stream.read(&mut buf[..remaining.len()]));
        match read {
            Ok(n) if n > 0 && remaining.starts_with(&buf[..n]) => {
                self.matched += n;
                return self.matched == N;
            }
            Err(e) if matches!(e.kind(), WouldBlock | TimedOut) => {}
            _ => self.stream = None,
        }
        false
    }
}

/// Echoes guest boot progress and worker errors while the host waits for SSH.
struct Progress {
    log: Option<File>,
    pending: Vec<u8>,
}

impl Progress {
    /// Without `from_start`, skips earlier lines. If the log is unavailable, emits nothing.
    fn open(vm: &Vm, from_start: bool) -> Self {
        let log = File::open(vm.console_log())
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

    /// Return complete messages once, without their prefixes or control characters.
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
            let line = String::from_utf8_lossy(line);
            let line = line.trim_end();
            if let Some(text) = line
                .strip_prefix(guest::INIT_PROGRESS)
                .or_else(|| line.strip_prefix(crate::ERROR_PREFIX))
            {
                lines.push(guest::printable(text));
            }
        }
        self.pending.drain(..=end);
        lines
    }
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
    if let Err(e) = shut_down(vm)
        && vm.running()?
    {
        if force {
            return kill(vm, guard);
        }
        return Err(err(format!("{e}; use stop -f as a last resort")));
    }
    vmm::wait_for_nat(&vm.dir())
}

/// Asks the guest's bootstrap to power off and waits for it.
/// It needs neither sshd nor the user's root.
fn shut_down(vm: &Vm) -> Result<()> {
    let mut progress = Progress::open(vm, false);
    let refused = "the guest did not accept the stop request";
    let socket = vm.control_socket();
    // One connection is one request, kept until the guest replies.
    let mut probe = Probe::default();
    wait::until(STOP_REQUEST_TIMEOUT, refused, || {
        // The guest may have stopped, or not be listening yet.
        let accepted = probe.greeted(&socket, guest::STOP_ACCEPTED, PROBE_TIMEOUT);
        Ok(accepted || !vm.running()?)
    })?;
    let secs = STOP_TIMEOUT.as_secs();
    let still_running = format!("VM is still running {secs}s after the stop request");
    lock::wait_released(&vm.lease_path(), STOP_TIMEOUT, &still_running, || {
        // stop.d hooks that fail.
        progress.echo(vm.name());
    })?;
    progress.echo(vm.name());
    Ok(())
}

/// Runs `copy` while the running guest's overlay disk is frozen, so it sees a clean
/// filesystem. `meanwhile` runs while the guest freezes, which can take as long as
/// flushing its dirty pages; the guest stays frozen until it returns. The guest thaws
/// once told to or once the connection closes, so a failure or a killed omvm never
/// leaves the guest frozen.
pub fn while_frozen(
    vm: &Vm,
    _guard: &lock::LifecycleGuard,
    meanwhile: impl FnOnce() -> Result<()>,
    copy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let console = vm.console_log();
    let not_frozen = || {
        err(format!(
            "the guest could not freeze its disk; see {}",
            console.display()
        ))
    };
    let mut stream = UnixStream::connect(vm.freeze_socket()).map_err(|_| not_frozen())?;
    meanwhile()?;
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
    let worker = omvm_pin::Process::pin(vm.worker_pid()?, &vm.lease_path());
    if vm.running()? {
        worker?.kill()?;
    }
    let held = "VM worker did not release its disks after forced stop";
    lock::wait_released(&vm.lease_path(), KILL_TIMEOUT, held, || ())?;
    vmm::wait_for_nat(&vm.dir())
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
    use std::thread;
    use std::thread::JoinHandle;

    const LONG: Duration = Duration::from_secs(60);

    /// A VM directory with an empty console log and the lease of a worker from this release.
    fn vm(name: &str) -> Vm {
        let vm = vm::scratch(name);
        File::create(vm.console_log()).unwrap();
        fs::write(vm.lease_path(), vm::lease_text(2)).unwrap();
        vm
    }

    /// The lifecycle lock of `vm`.
    fn lifecycle_lock(vm: &Vm) -> lock::LifecycleGuard {
        fs::create_dir_all(vm.state().join(lock::DIR)).unwrap();
        lock::lifecycle(vm.state(), vm.name()).unwrap()
    }

    #[test]
    fn probe_keeps_its_connection_until_the_greeting() {
        let dir = scratch("probe-keeps");
        let socket = dir.join("s.sock");
        let short = Duration::from_millis(10);
        let mut probe = Probe::default();
        assert!(!probe.greeted(&socket, b"ok\n", short));
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(!probe.greeted(&socket, b"ok\n", short));
        let mut guest = listener.accept().unwrap().0;
        assert!(!probe.greeted(&socket, b"ok\n", short));
        guest.write_all(b"o").unwrap();
        assert!(!probe.greeted(&socket, b"ok\n", LONG));
        guest.write_all(b"k\n").unwrap();
        assert!(probe.greeted(&socket, b"ok\n", LONG));
        listener.set_nonblocking(true).unwrap();
        let reconnected = listener.accept().map(|_| ()).map_err(|e| e.kind());
        assert_eq!(reconnected, Err(io::ErrorKind::WouldBlock));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn probe_reconnects_after_a_wrong_or_missing_greeting() {
        let dir = scratch("probe-reconnects");
        let socket = dir.join("s.sock");
        let short = Duration::from_millis(10);
        let listener = UnixListener::bind(&socket).unwrap();
        let mut probe = Probe::default();
        for reply in [&b"no\n"[..], b"", b"ok\n"] {
            assert!(!probe.greeted(&socket, b"ok\n", short));
            listener.accept().unwrap().0.write_all(reply).unwrap();
            assert_eq!(probe.greeted(&socket, b"ok\n", LONG), reply == b"ok\n");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn progress_shows_complete_guest_and_worker_messages_once() {
        let vm = vm("progress");
        let log = vm.console_log();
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
        append
            .write_all(b"omvm-init: \x1b]0;title\x07a\x1b[2Jb\xc2\x9bc\n")
            .unwrap();
        assert_eq!(running.read(), ["]0;titlea[2Jbc"]);
        append.write_all(b"omvm: load libkrun").unwrap();
        assert!(running.read().is_empty());
        append.write_all(b"fw 6: missing\n").unwrap();
        assert_eq!(running.read(), ["load libkrunfw 6: missing"]);
        assert!(running.read().is_empty());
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
        sys::inherit_fd(&mut command, fd);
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
        let guard = claim_provision_lock(&vm, &dir, guard).unwrap();
        drop(guard);
        let guard = lock::lifecycle(state, vm.name()).unwrap();
        assert!(vm.provisioning().unwrap());

        thread::scope(|scope| {
            let next = scope.spawn(|| {
                let dir = vm.open_dir().unwrap();
                let guard = claim_provision_lock(&vm, &dir, guard).unwrap();
                (guard, dir)
            });
            let lifecycle = lock::open(&state.join(lock::DIR).join(vm.name())).unwrap();
            let released = wait::until(Duration::from_secs(2), "lifecycle still locked", || {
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
    fn copies_run_between_freeze_and_thaw_even_on_failure() {
        for expected in [Ok(()), Err("copy failed")] {
            let vm = vm("frozen");
            let bootstrap = guest_freezer(vm.freeze_socket(), guest::FROZEN, guest::THAWED);

            let mut copied = false;
            let copy = || {
                copied = true;
                expected.map_err(err)
            };
            let result = while_frozen(&vm, &lifecycle_lock(&vm), || Ok(()), copy);
            assert!(copied);
            assert_eq!(
                result.map_err(|e| e.to_string()),
                expected.map_err(str::to_owned)
            );
            assert_eq!(bootstrap.join().unwrap(), b"\n");
            fs::remove_dir_all(vm.state()).unwrap();
        }
    }

    #[test]
    fn nothing_is_copied_unless_the_guest_freezes_and_thaws() {
        let vm = vm("not-frozen");
        let copy = || -> Result<()> { panic!("copied without a freeze") };
        let e = while_frozen(&vm, &lifecycle_lock(&vm), || Ok(()), copy).unwrap_err();
        assert!(e.to_string().contains("could not freeze"), "{e}");

        let bootstrap = guest_freezer(vm.freeze_socket(), b"fsfreeze: failed\n", b"");
        let e = while_frozen(&vm, &lifecycle_lock(&vm), || Ok(()), copy).unwrap_err();
        assert!(e.to_string().contains("could not freeze"), "{e}");
        bootstrap.join().unwrap();

        fs::remove_file(vm.freeze_socket()).unwrap();
        let bootstrap = guest_freezer(vm.freeze_socket(), guest::FROZEN, b"");
        let e = while_frozen(&vm, &lifecycle_lock(&vm), || Ok(()), || Ok(())).unwrap_err();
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
        fs::remove_file(vm.console_log()).unwrap();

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
