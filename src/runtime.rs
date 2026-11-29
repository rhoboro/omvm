use crate::{Result, VERSION, err, lock, remove_file_if_exists, ssh, vm::Vm};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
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
const CONSOLE: &str = "console.log";

fn launch(vm: &Vm, lease: &File, rescue: bool, config_dir: &Path) -> Result<Child> {
    if !rescue && vm.config()?.ssh_agent {
        ssh::require_agent_keys()?;
    }
    // libkrun creates the sockets and fails if a crashed worker left one behind.
    remove_file_if_exists(&vm.ssh_socket())?;
    remove_file_if_exists(&vm.control_socket())?;
    remove_file_if_exists(&vm.freeze_socket())?;
    if rescue {
        File::create(vm.rescue())?;
    } else {
        remove_file_if_exists(&vm.rescue())?;
    }
    ssh::write_config(vm, config_dir)?;
    // The last worker's PID must not be taken for the new one's.
    lease.set_len(0)?;
    let log_file = File::create(vm.dir.join(CONSOLE))?;
    let fd = lease.as_raw_fd();
    let mut worker = vmm_command("__worker", &vm.dir)?;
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

/// This binary as the process that runs the VM in `dir`.
pub fn vmm_command(action: &str, dir: &Path) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(action).arg(dir);
    // libkrun, libkrunfw, and libslirp are dlopen'd by bare soname, so only the loader search
    // path can find them. Scope it to the worker instead of the user's shell. The fallback
    // variable is searched last, so a user's DYLD_LIBRARY_PATH still takes precedence.
    #[cfg(target_os = "macos")]
    command.env(
        "DYLD_FALLBACK_LIBRARY_PATH",
        ["libkrun", "libkrunfw", "libslirp"]
            .map(|formula| format!("{}/{formula}/lib", crate::HOMEBREW))
            .join(":"),
    );
    Ok(command)
}

/// The caller holds the lifecycle lock; the worker owns the VM lease after spawn.
/// With `rescue`, boots the pristine base with the VM's system at /rescue.
pub fn start(vm: &Vm, rescue: bool, config_dir: &Path) -> Result<()> {
    // Drop the parent's lease before checking whether the worker is still alive.
    let new_worker = match vm.lease()? {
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
    eprintln!(
        "{}: {} up to {}s for SSH (log: {})",
        vm.name(),
        if new_worker.is_some() {
            "booting, waiting"
        } else {
            "waiting"
        },
        START_TIMEOUT.as_secs(),
        vm.dir.join(CONSOLE).display()
    );
    let mut progress = Progress::open(vm, new_worker.is_some())?;
    if let Err(e) = wait_for_ssh(vm, &mut progress) {
        if let Some(mut worker) = new_worker {
            let _ = worker.kill();
            let _ = worker.wait();
        }
        return Err(err(format!("{e}; see {}", vm.dir.join(CONSOLE).display())));
    }
    Ok(())
}

/// Runs `init` in a new VM once; a failure keeps the VM running for a retry.
/// Releases the lifecycle lock `guard` first, so `-f` can end a VM whose init.sh hangs.
pub fn provision(state: &Path, vm: &Vm, init: &str, guard: File) -> Result<()> {
    if vm.provisioned().is_file() {
        return Ok(());
    }
    if init.trim().is_empty() {
        File::create(vm.provisioned())?;
        return Ok(());
    }
    let dir = vm.open_dir()?;
    drop(guard);
    dir.lock()?;
    if !vm.is_dir(&dir)? {
        return Err(err("VM was deleted during guest setup"));
    }
    // Another start may have finished meanwhile.
    if vm.provisioned().is_file() {
        return Ok(());
    }
    eprintln!("{}: running init.sh", vm.name());
    // No time limit: init.sh may install a lot. ServerAlive detects a dead guest.
    let status = ssh::script_command(vm, init, &[], false)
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

fn wait_for_ssh(vm: &Vm, progress: &mut Progress) -> Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    poll_until(deadline, || {
        progress.echo(vm.name());
        if !vm.running()? {
            return Err(err("VM worker exited during startup"));
        }
        // Readiness checks only the banner; authentication happens on login.
        Ok(greets(&vm.ssh_socket(), b"SSH-", SSH_PROBE_TIMEOUT).then_some(()))
    })?
    .ok_or_else(|| err("timed out waiting for guest SSH"))
}

/// Echoes the guest bootstrap's `omvm-init: ` lines from the console log while
/// the host waits, so a slow first boot shows what it is doing.
struct Progress {
    log: File,
    pending: Vec<u8>,
}

impl Progress {
    /// Without `from_start`, skips what an already running VM logged earlier.
    fn open(vm: &Vm, from_start: bool) -> io::Result<Self> {
        let mut log = File::open(vm.dir.join(CONSOLE))?;
        if !from_start {
            log.seek(SeekFrom::End(0))?;
        }
        Ok(Self {
            log,
            pending: Vec::new(),
        })
    }

    fn echo(&mut self, name: &str) {
        for text in self.read() {
            eprintln!("{name}: {text}");
        }
    }

    /// The complete `omvm-init: ` lines logged since the last read, without the prefix.
    fn read(&mut self) -> Vec<String> {
        let mut lines = vec![];
        // Progress is best effort; the log stays available on disk.
        if self.log.read_to_end(&mut self.pending).is_err() {
            return lines;
        }
        while let Some(end) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            if let Some(text) = String::from_utf8_lossy(&line)
                .trim_end()
                .strip_prefix("omvm-init: ")
            {
                lines.push(text.to_owned());
            }
        }
        lines
    }
}

/// Whether the guest sends `greeting` first. Until it listens, the socket is missing
/// or the connection closes at once.
fn greets<const N: usize>(socket: &Path, greeting: &[u8; N], timeout: Duration) -> bool {
    let mut received = [0; N];
    UnixStream::connect(socket)
        .and_then(|mut stream| {
            stream.set_read_timeout(Some(timeout))?;
            stream.read_exact(&mut received)
        })
        .is_ok()
        && &received == greeting
}

/// The caller holds the lifecycle lock until shutdown finishes or fails.
pub fn stop(vm: &Vm, force: bool) -> Result<()> {
    if !vm.running()? {
        return Ok(());
    }
    if !force && vm.provisioning()? {
        return Err(err(
            "init.sh is running; wait for it or use stop -f to interrupt it",
        ));
    }
    let result = shut_down(vm);
    if result.is_ok() || !vm.running()? {
        return Ok(());
    }
    if !force {
        return result.map_err(|e| err(format!("{e}; use stop -f as a last resort")));
    }
    kill(vm)
}

/// Asks the guest's bootstrap to power off and waits for it.
/// It needs neither sshd nor the user's root.
fn shut_down(vm: &Vm) -> Result<()> {
    let mut progress = Progress::open(vm, false)?;
    poll_until(Instant::now() + STOP_REQUEST_TIMEOUT, || {
        // The guest may have stopped, or not be listening yet.
        let accepted = greets(&vm.control_socket(), b"ok\n", STOP_REQUEST_TIMEOUT);
        Ok((accepted || !vm.running()?).then_some(()))
    })?
    .ok_or_else(|| err("the guest did not accept the stop request"))?;
    poll_until(Instant::now() + STOP_TIMEOUT, || {
        // stop.d hooks that fail.
        progress.echo(vm.name());
        Ok((!vm.running()?).then_some(()))
    })?
    .ok_or_else(|| {
        err(format!(
            "VM is still running {}s after the stop request",
            STOP_TIMEOUT.as_secs()
        ))
    })
}

/// Runs `copy` while the running guest's overlay disk is frozen, so it sees a clean
/// filesystem. The guest thaws once told to or once the connection closes, so a
/// failure or a killed omvm never leaves the guest frozen. The caller holds the
/// lifecycle lock.
pub fn while_frozen(vm: &Vm, copy: impl FnOnce() -> Result<()>) -> Result<()> {
    if !vm.worker_is_current()? {
        return Err(err(
            "VM is running another omvm release; stop or restart it first",
        ));
    }
    let console = vm.dir.join(CONSOLE);
    let not_frozen = || {
        err(format!(
            "the guest could not freeze its disk; see {}",
            console.display()
        ))
    };
    let mut stream = UnixStream::connect(vm.freeze_socket()).map_err(|_| not_frozen())?;
    stream.set_read_timeout(Some(FREEZE_TIMEOUT))?;
    if !receives(&stream, b"frozen\n") {
        return Err(not_frozen());
    }
    let copied = copy();
    let thawed = stream.write_all(b"\n").is_ok() && receives(&stream, b"thawed\n");
    copied?;
    if !thawed {
        return Err(err(format!(
            "the guest did not confirm that its disk was thawed; see {}",
            console.display()
        )));
    }
    Ok(())
}

fn receives<const N: usize>(mut stream: impl Read, expected: &[u8; N]) -> bool {
    let mut received = [0; N];
    stream.read_exact(&mut received).is_ok() && &received == expected
}

/// Stops the worker of a running VM without waiting for the guest; passt stops on socket EOF.
pub fn kill(vm: &Vm) -> Result<()> {
    let pid = vm.worker_pid()?;
    // The lease is still held, so the PID still belongs to the worker that wrote it.
    // SAFETY: kill takes plain integers and has no memory-safety preconditions.
    if vm.running()? && unsafe { libc::kill(pid, libc::SIGKILL) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    poll_until(Instant::now() + KILL_TIMEOUT, || {
        Ok((!vm.running()?).then_some(()))
    })?
    .ok_or_else(|| err("VM worker did not release its disks after forced stop"))
}

fn poll_until<T>(
    deadline: Instant,
    mut check: impl FnMut() -> Result<Option<T>>,
) -> Result<Option<T>> {
    loop {
        let ready = check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if ready.is_some() || remaining.is_zero() {
            return Ok(ready);
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scratch, vm};
    use std::fs::{self, OpenOptions};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::thread::JoinHandle;

    const LONG: Duration = Duration::from_secs(60);

    /// A VM directory with an empty console log and the lease of a worker from this release.
    fn vm(name: &str) -> Vm {
        let vm = Vm { dir: scratch(name) };
        File::create(vm.dir.join(CONSOLE)).unwrap();
        fs::write(vm.lease_path(), vm::lease_text(2)).unwrap();
        vm
    }

    #[test]
    fn polling_ends_at_a_result_an_error_or_the_deadline() {
        let mut calls = 0;
        let ready = poll_until(Instant::now() + LONG, || {
            calls += 1;
            Ok((calls == 3).then_some(calls))
        });
        assert_eq!(ready.unwrap(), Some(3));
        assert!(poll_until(Instant::now() + LONG, || Err::<Option<()>, _>(err("x"))).is_err());
        assert_eq!(poll_until(Instant::now(), || Ok(None::<()>)).unwrap(), None);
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
    fn progress_shows_complete_bootstrap_lines_once() {
        let vm = vm("progress");
        let log = vm.dir.join(CONSOLE);
        fs::write(&log, "omvm-init: earlier\n").unwrap();
        let mut from_start = Progress::open(&vm, true).unwrap();
        let mut running = Progress::open(&vm, false).unwrap();
        let mut append = OpenOptions::new().append(true).open(&log).unwrap();
        append
            .write_all(b"[ 0.1] kernel\nomvm-init: mounting\nomvm-init: half")
            .unwrap();
        assert_eq!(from_start.read(), ["earlier", "mounting"]);
        assert_eq!(running.read(), ["mounting"]);
        assert!(running.read().is_empty());
        append.write_all(b" done\n").unwrap();
        assert_eq!(running.read(), ["half done"]);
        fs::remove_dir_all(&vm.dir).unwrap();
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
            if frozen != b"frozen\n" {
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
        let guest = guest_freezer(vm.freeze_socket(), b"frozen\n", b"thawed\n");
        let mut copied = false;
        while_frozen(&vm, || {
            copied = true;
            Ok(())
        })
        .unwrap();
        assert!(copied);
        assert_eq!(guest.join().unwrap(), b"\n");
        fs::remove_dir_all(&vm.dir).unwrap();
    }

    #[test]
    fn failed_copies_still_thaw() {
        let vm = vm("copy-fails");
        let guest = guest_freezer(vm.freeze_socket(), b"frozen\n", b"thawed\n");
        let e = while_frozen(&vm, || Err(err("copy failed"))).unwrap_err();
        assert_eq!(e.to_string(), "copy failed");
        assert_eq!(guest.join().unwrap(), b"\n");
        fs::remove_dir_all(&vm.dir).unwrap();
    }

    #[test]
    fn nothing_is_copied_unless_the_guest_freezes_and_thaws() {
        let vm = vm("not-frozen");
        let copy = || -> Result<()> { panic!("copied without a freeze") };
        let e = while_frozen(&vm, copy).unwrap_err();
        assert!(e.to_string().contains("could not freeze"), "{e}");

        let guest = guest_freezer(vm.freeze_socket(), b"fsfreeze: failed\n", b"");
        let e = while_frozen(&vm, copy).unwrap_err();
        assert!(e.to_string().contains("could not freeze"), "{e}");
        guest.join().unwrap();

        fs::remove_file(vm.freeze_socket()).unwrap();
        let guest = guest_freezer(vm.freeze_socket(), b"frozen\n", b"");
        let e = while_frozen(&vm, || Ok(())).unwrap_err();
        assert!(e.to_string().contains("did not confirm"), "{e}");
        guest.join().unwrap();
        fs::remove_dir_all(&vm.dir).unwrap();
    }

    #[test]
    fn workers_from_other_releases_are_not_frozen() {
        let vm = vm("outdated");
        let copy = || -> Result<()> { panic!("copied from an outdated worker") };
        for lease in ["2\n", "2\n0.0.1\n"] {
            fs::write(vm.lease_path(), lease).unwrap();
            let e = while_frozen(&vm, copy).unwrap_err();
            assert!(e.to_string().starts_with("VM is running another"), "{e}");
        }
        fs::remove_dir_all(&vm.dir).unwrap();
    }

    #[test]
    fn stop_leaves_init_sh_alone_without_force() {
        let vm = vm("stop");
        // Nothing to stop.
        stop(&vm, false).unwrap();
        let worker = vm.lease().unwrap().unwrap();
        let init = vm.open_dir().unwrap();
        init.lock().unwrap();
        let e = stop(&vm, false).unwrap_err();
        assert!(e.to_string().starts_with("init.sh is running"), "{e}");
        assert!(vm.running().unwrap());
        worker.unlock().unwrap();
        init.unlock().unwrap();
        fs::remove_dir_all(&vm.dir).unwrap();
    }

    #[test]
    fn shutdown_waits_for_the_worker_after_the_guest_accepts() {
        let vm = vm("shutdown");
        // Nothing to ask a stopped VM.
        shut_down(&vm).unwrap();

        let worker = vm.lease().unwrap().unwrap();
        let listener = UnixListener::bind(vm.control_socket()).unwrap();
        let guest = thread::spawn(move || {
            listener.accept().unwrap().0.write_all(b"ok\n").unwrap();
            // Powering off ends the worker. Unlocked rather than closed: a process that
            // another test is spawning may briefly share the descriptor.
            worker.unlock().unwrap();
        });
        shut_down(&vm).unwrap();
        guest.join().unwrap();
        assert!(!vm.running().unwrap());
        fs::remove_dir_all(&vm.dir).unwrap();
    }
}
