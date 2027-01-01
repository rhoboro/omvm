# Chapter 5: Locking and Process Lifecycle Management — `src/lock.rs`, `src/lifecycle/`, `crates/omvm-pin`

English | [日本語](../ja/omvm_internals/05-locks-and-lifecycle.md)

Because `omvm` has no central daemon, multiple CLI processes and editor `ProxyCommand` invocations can run concurrently against the same state directory. Preventing race conditions, tracking whether a VM is running, and safely signaling a stuck worker process all depend on kernel file locks (`flock`) and OS-specific process handles.

This chapter covers `src/lock.rs`, `src/lifecycle/`, and `crates/omvm-pin`.

## 5.1 Background: `flock(2)`, Descriptor Inheritance, and PID Recycling

### 1. Advisory File Locks with `flock(2)`

`flock(2)` (exposed in Rust's standard library since 1.89 via `File::lock`, `File::lock_shared`, `File::try_lock`, `File::try_lock_shared`, and `File::unlock`) provides advisory locks with three key properties:

- Exclusive vs. shared locks: An exclusive lock (`lock`) can be held by only one open file description at a time. A shared lock (`lock_shared`) can be held by any number of readers simultaneously as long as no exclusive lock is held.
- Bound to open file descriptions, not PIDs: An `flock` lock is associated with the kernel's open file description (`struct file`), not the process ID. If a process forks or spawns a child that inherits the file descriptor, the lock remains held until every duplicate of that descriptor is closed. Conversely, if a holder crashes or is killed with `SIGKILL`, the kernel closes its descriptors automatically and releases the lock immediately—eliminating stale lock files.
- `FD_CLOEXEC` (Close-on-Exec): By default, Rust marks every file descriptor it opens with `FD_CLOEXEC`, causing the kernel to close the descriptor across `execve(2)`. When a parent intentionally wants to hand a locked descriptor to a specific child process (such as passing the VM `lease` to `omvm __worker` or `nat.lease` to `omvm __nat`), it must clear `FD_CLOEXEC` on that descriptor in the child right before `exec`.

### 2. PID Recycling and TOCTOU Races

Suppose `omvm stop -f` wants to force-kill a stuck worker process whose PID (`12345`) is recorded in `<VM>/lease`. A naive implementation reads `12345` from the file and calls `kill(12345, SIGKILL)`.

This contains a classic time-of-check to time-of-use (TOCTOU) race:

1. `omvm stop -f` reads PID `12345` from `lease`.
2. Immediately afterward, worker `12345` exits on its own.
3. The OS kernel reuses PID `12345` for an unrelated user process.
4. `omvm stop -f` calls `kill(12345, SIGKILL)` and kills the innocent process.

On Linux, there is an additional hazard: if the caller is running in a different PID namespace whose `/proc` is mounted from another namespace, PID `12345` in `/proc` might not refer to the worker at all.

To eliminate this race, the killer must first acquire an unforgeable, generation-bound handle to the process, then verify that `<VM>/lease` is still locked, and finally send `SIGKILL` through that handle. Section 5.5 examines how `crates/omvm-pin` implements this on both Linux and macOS.

## 5.2 Lock Hierarchy and Compile-Time Guards (`src/lock.rs`)

`omvm` uses six `flock` locks:

| Lock | Path | Mode | Holder and Purpose |
| --- | --- | --- | --- |
| State lock | `$OMVM_HOME/.locks/.state` | Exclusive | CLI. Serializes changes to `.base`, `.images`, and `.templates`. |
| Network lock | `$OMVM_HOME/.locks/.networks` | Exclusive | CLI. Serializes updates to `networks.conf`. |
| Lifecycle lock | `$OMVM_HOME/.locks/<VM>` | Exclusive | CLI. Serializes operations on a specific VM (lives outside `<VM>/` so it survives VM deletion and recreation). |
| VM lease | `$OMVM_HOME/<VM>/lease` | Exclusive | `omvm __worker`. Held for the worker's entire lifetime; indicates the VM is running. |
| NAT lease | `$OMVM_HOME/<VM>/nat.lease` | Exclusive | `omvm __nat`. Held until all forwarded host ports are closed. |
| Directory lock | `$OMVM_HOME/<VM>/` | Exclusive | CLI running `init.sh`. Indicates guest provisioning is in progress. |

Commands acquire lifecycle locks before the state or network lock. They never hold the state and network locks together. When `delete --all` locks multiple VMs, it acquires their lifecycle locks in sorted name order. This strict lock ordering makes deadlocks impossible.

To ensure callers cannot forget to take a lock, `StateGuard`, `LifecycleGuard`, and `LockedVm` have private fields and are built only by taking the lock:

```rust
// src/lock.rs
/// Proof that the state lock is held. Functions that need it take a reference.
pub struct StateGuard {
    _file: File,
}

/// Proof that the lifecycle lock of the VM in `dir` is held.
pub struct LifecycleGuard {
    _file: File,
    dir: PathBuf,
}

/// Serializes disk preparation and directory publication.
pub fn state(state: &Path) -> Result<StateGuard> {
    Ok(StateGuard {
        _file: lock(&state.join(DIR).join(".state"))?,
    })
}

/// Serializes changes to the VM `name`, until the guard is dropped. Use `Vm::lock`.
pub fn lifecycle(state: &Path, name: &str) -> Result<LifecycleGuard> {
    // Kept apart from the VM directory, so the lock outlives deletion and re-creation.
    Ok(LifecycleGuard {
        _file: lock(&state.join(DIR).join(name))?,
        dir: state.join(name),
    })
}
```

```rust
// src/vm.rs
/// A VM whose lifecycle lock is held. Functions that need the lock take a reference.
pub struct LockedVm {
    vm: Vm,
    lock: LifecycleGuard,
}
```

Functions that mutate state or VM lifecycle require `&StateGuard` or `&LockedVm` in their signatures, turning a potential concurrency bug into a compile-time error. `LockedVm` holds the VM together with its lock, so the lock of another VM cannot be passed by mistake. `Disk::resize`, which `vm` depends on, takes a `&LifecycleGuard` and resizes the disk in the directory that the guard names.

`LockedVm::into_stopped` checks that no worker is running and returns a `StoppedVm`, which `transfer::export`, `StoppedVm::resize`, and `StoppedVm::save` require. `lifecycle::start` takes a `&LockedVm`, so the VM stays stopped until `into_locked` consumes the `StoppedVm`. There is no counterpart for running VMs, since a guest can power off at any time.

### Non-Disruptive Lock Probing (`lock::held`) and Blocking Waits (`lock::wait_free`)

How should `omvm list` or `vm.running()` check whether `<VM>/lease` is held by a worker? If a probe called `file.try_lock()` (requesting an exclusive lock), then on a stopped VM the probe itself would briefly hold the exclusive lock—causing a concurrent probe or `start` to think a worker was running.

Instead, `lock::held` probes with a shared lock (`try_lock_shared`):

```rust
// src/lock.rs
/// Whether another process holds `file`'s exclusive lock. Probes share their lock,
/// so they never mistake each other for a holder.
pub fn held(file: &File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => file.unlock().map(|()| false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}
```

Because shared locks do not conflict with one another, any number of concurrent probes can check `lease` without blocking each other, while an exclusive lock held by `__worker` reliably returns `WouldBlock`. And when `Vm::lease` tries to acquire the exclusive lock to launch a worker, if `try_lock()` returns `WouldBlock` while `lock::held(&file)?` is false, it knows only a shared probe was in the way and retries after 1 ms.

Similarly, when `stop` waits for the worker or NAT process to exit and release its lease, `wait_free` avoids polling loops:

```rust
// src/lock.rs
fn wait_free(file: File, timeout: Duration, mut on_tick: impl FnMut()) -> io::Result<bool> {
    const TICK: Duration = Duration::from_millis(100);
    if !held(&file)? {
        return Ok(true);
    }
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().spawn(move || {
        let _ = tx.send(file.lock_shared().and_then(|()| file.unlock()));
    })?;
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        match rx.recv_timeout(TICK.min(remaining)) {
            Ok(result) => return result.map(|()| true),
            Err(mpsc::RecvTimeoutError::Timeout) => on_tick(),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("lock waiter exited without a result"));
            }
        }
    }
}
```

Polling every 10 ms would add up to 10 ms of idle delay after the worker exits. By spawning a helper thread that blocks in `file.lock_shared()`, the kernel wakes the thread the microsecond the worker closes its descriptor, while the main thread remains free to enforce the timeout and echo console progress every 100 ms.

## 5.3 Pinning Running Worker Binaries (`src/lifecycle/binary.rs`)

If a user upgrades `omvm` via `cargo install` or `brew upgrade` while VMs are running, what happens when a running worker spawns `omvm __action_monitor` for a host action? If the worker invoked the newly installed binary path, a change in internal CLI arguments could break the running VM. On the other hand, if `omvm` created a fresh hard link inside each VM's directory (`<VM>/omvm`), macOS would treat every new path as an uncached executable and spend ~20 ms verifying its code signature on the first `exec`.

`src/lifecycle/binary.rs` solves both problems by caching hard links per binary identity in `$OMVM_HOME/.bin/<dev>-<ino>-<mtime>/omvm`:

```rust
// src/lifecycle/binary.rs
fn current_binary_key() -> Result<(PathBuf, String)> {
    use std::os::unix::fs::MetadataExt;
    let installed = std::env::current_exe()?.canonicalize()?;
    let meta = fs::metadata(&installed)?;
    let key = format!("{}-{}-{}", meta.dev(), meta.ino(), meta.mtime());
    Ok((installed, key))
}
```

1. Every VM started by the same installed `omvm` binary shares a single hard link at `.bin/<dev>-<ino>-<mtime>/omvm`, keeping macOS's execution verification cache warm across `create` and `start`.
2. Both `link_executable` and the worker itself (`_binary_pin` in `src/vmm/mod.rs`) hold a shared `flock` (`lock_shared`) on their `.bin/<key>/omvm` file for the lifetime of the VM.
3. During `start` and `delete`, `sweep_bin_dir` iterates over `.bin/*` entries other than the current binary and attempts a non-blocking exclusive lock (`file.try_lock()`). Entries still held by a running worker fail the exclusive lock check and are kept; unheld entries from older builds are automatically deleted.

## 5.4 Launching the Worker, Probing SSH, and Handing Off Provisioning (`src/lifecycle/mod.rs`)

Let us trace `launch` in `src/lifecycle/mod.rs`:

```rust
// src/lifecycle/mod.rs
fn launch(vm: &Vm, lease: WorkerLease, rescue: bool, config_dir: &Path) -> Result<(Child, File)> {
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
    ssh::write_config(vm, vm.dir(), config_dir)?;
    let fd = lease.into_worker_fd()?;
    let log_file = File::create(vm.console_log())?;
    let (executable, binary) = binary::link_executable(vm)?;
    let mut worker = vmm::command(&executable, "__worker", vm.dir());
    worker
        .arg(fd.as_raw_fd().to_string())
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
```

`lease.into_worker_fd()` truncates `<VM>/lease` to zero bytes (erasing the previous worker's PID) and returns it as an `OwnedFd`. `sys::inherit_fd` moves `fd` into the command, so the parent's copy closes when `launch` returns, and clears `FD_CLOEXEC` on it inside `pre_exec`, while `libc::setsid()` places the worker in a new session detached from the controlling terminal.

Once spawned, `wait_for_ssh` waits for the guest's `sshd` greeting (`"SSH-"`) on `<VM>/ssh.sock`:

```rust
// src/lifecycle/mod.rs
#[derive(Default)]
struct Probe {
    stream: Option<UnixStream>,
    matched: usize,
}

impl Probe {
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
```

Notice that when `stream.read` times out after `PROBE_TIMEOUT` (200 ms), `self.stream` is kept open across polling iterations. As we saw in Chapter 3, the guest's `socat` SSH relay forks a process for each incoming connection that retries `127.0.0.1:22` every 1 ms. Keeping a single connection open from the host ensures only one retrying `socat` child runs inside the guest, preventing connection storms from starving a 1-vCPU guest during boot.

### Handing Off to the Provisioning Lock (`start_and_claim`)

After SSH answers on a newly created VM, `omvm` runs the user's `~/.config/omvm/init.sh`. Because `init.sh` may spend tens of seconds installing packages, holding the lifecycle lock (`.locks/<VM>`) the entire time would block concurrent `omvm ssh`, `omvm stop -f`, or `omvm delete -f` commands.

`start_and_claim` avoids this by acquiring an exclusive `flock` on the VM directory itself (`<OMVM_HOME>/<VM>`) while still holding the lifecycle lock, and then releasing that lock before running `init.sh`. While `init.sh` runs, `vm.provisioning()` returns `true` (causing normal `stop` and `image create` to decline politely), while `ssh`, `stop -f`, and `delete -f` remain unblocked.

## 5.5 Race-Free Process Pinning and Forced Termination (`crates/omvm-pin`)

When a graceful shutdown over `ctl.sock` fails or `omvm stop -f` / `delete -f` is invoked, `lifecycle::kill` terminates the worker using `crates/omvm-pin`:

```rust
// src/lifecycle/mod.rs
/// Stops the worker without waiting for the guest.
pub fn kill(vm: &LockedVm) -> Result<()> {
    // Pin, then check the lease, as docs/omvm_internals/05-locks-and-lifecycle.md explains.
    let worker = omvm_pin::Process::pin(vm.worker_pid()?, &vm.lease_path());
    if vm.running()? {
        worker?.kill()?;
    }
    let held = "VM worker did not release its disks after forced stop";
    lock::wait_released(&vm.lease_path(), KILL_TIMEOUT, held, || ())?;
    vmm::wait_for_nat(vm.dir())
}
```

Look closely at the three steps:

1. Read the PID from `lease` and pin the OS process handle (`omvm_pin::Process::pin`).
2. Check `if vm.running()?` (verifying that `<VM>/lease` is still exclusively locked right now).
3. If `vm.running()?` is true—and because `LockedVm` holds the lifecycle lock, no new worker could have started—the worker was definitely alive when `pin` was called in step 1. Therefore, the pinned handle `worker` is guaranteed to refer to that exact worker instance. Even if the worker exits in the microsecond between step 2 and `worker?.kill()?` and its PID is recycled, signaling the pinned handle is a harmless no-op (`ESRCH`).

### Linux Implementation: `/proc/<pid>` Directory FD and `pidfd_send_signal`

```rust
// crates/omvm-pin/src/linux.rs
/// A procfs process directory, which keeps referring to the same process.
pub struct Process(File);

impl Process {
    /// Fails unless the process is the worker holding `lease`: this /proc may number
    /// PIDs in another namespace than the worker's.
    pub fn pin(pid: libc::pid_t, lease: &Path) -> io::Result<Self> {
        let dir = File::open(format!("/proc/{pid}"))?;
        // Read through the pinned directory, so a reused PID cannot redirect it.
        let pinned = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let lease = fs::metadata(lease)?;
        let not_worker =
            || io::Error::other(format!("process {pid} in /proc is not the VM's worker"));
        let fd = lease_fd(&fs::read(format!("{pinned}/cmdline"))?).ok_or_else(not_worker)?;
        // A worker keeps its lease descriptor open for life, so one stat identifies it.
        let held = match fs::metadata(format!("{pinned}/fd/{fd}")) {
            Ok(held) => held,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(not_worker()),
            Err(e) => {
                let context = format!("cannot inspect descriptor {fd} of process {pid}: {e}");
                return Err(io::Error::new(e.kind(), context));
            }
        };
        if (held.dev(), held.ino()) != (lease.dev(), lease.ino()) {
            return Err(not_worker());
        }
        Ok(Self(dir))
    }

    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: pidfd_send_signal accepts a procfs process directory descriptor.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        let e = io::Error::last_os_error();
        if rc < 0 && e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
        Ok(())
    }
}
```

On Linux, an open file descriptor to `/proc/<pid>` pins the kernel's underlying `struct pid` and is accepted directly by `pidfd_send_signal(2)`. Furthermore, to guard against `/proc` belonging to a different PID namespace than the worker, `Process::pin` inspects `cmdline` and `fd/<LEASE_FD>` through `/proc/self/fd/<dir_fd>` and verifies that the device and inode numbers `(held.dev(), held.ino())` match the VM's `lease` file on disk.

### macOS Implementation: `proc_pidinfo` (`pid_version`) and `audit_token_t`

macOS does not have `/proc` or PID namespaces, but the XNU kernel assigns every process a monotonically increasing generation number (`pid_version`):

```rust
// crates/omvm-pin/src/macos.rs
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

pub struct Process {
    pid: libc::pid_t,
    version: i32,
}

impl Process {
    /// macOS has no PID namespaces, so a held lease identifies the worker (see lifecycle::kill).
    pub fn pin(pid: libc::pid_t, _lease: &std::path::Path) -> io::Result<Self> {
        let mut identity = MaybeUninit::<Identity>::uninit();
        let size = size_of::<Identity>() as libc::c_int;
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
```

`Process::pin` queries `PROC_PIDUNIQIDENTIFIERINFO` via `proc_pidinfo` to capture `pid_version`. `Process::kill` then packs `(pid, version)` into an `audit_token_t` and calls `proc_signal_with_audittoken`, which the XNU kernel rejects with `ESRCH` if the PID has since exited or been reused for a new process generation.
