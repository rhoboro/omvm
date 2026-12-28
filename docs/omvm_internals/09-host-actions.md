# Chapter 9: Host Actions and Process Group Control — `src/action/`, `guest/omvm-action`

English | [日本語](../ja/omvm_internals/09-host-actions.md)

When working inside an isolated VM, a user or AI agent occasionally needs to trigger an operation on the host—such as opening a URL in the host browser (`gopen`, `preview`), creating a pull request with the host's authenticated `gh` CLI (`main-pr`), or powering off the VM from the inside (`poweroff`).

Passing host SSH keys or unrestricted `gh` tokens into the guest would defeat VM isolation. Instead, `omvm` provides "host actions" (`--actions`): executable scripts placed in `~/.config/omvm/actions/<NAME>` on the host can be invoked from the guest as ordinary commands of the same name.

This chapter examines how `src/action/` (`mod.rs`, `protocol.rs`, `monitor.rs`, `control.rs`) and `guest/omvm-action` implement the host-action RPC protocol and supervise action process groups.

## 9.1 Background: Process Groups, `waitid(WNOWAIT)`, and `close_range(2)`

### 1. Process Groups and `kill(-pgid)`

When a host action script runs, it may spawn child and grandchild processes (`git`, `gh`, `curl`, or background subshells). If the user presses `Ctrl-C` in the guest, or `omvm action cancel` is run on the host, or `--action-timeout` expires, or the main script exits while leaving helper processes behind, the entire tree of processes spawned by that action must be cleaned up.

By spawning the action script with `command.process_group(0)` (`setpgid(0, 0)`), the main script becomes the leader of a new process group whose PGID equals the script's PID. Passing a negative PID (`-pid`) to `kill(2)` delivers a signal to every process in that process group simultaneously.

### 2. Pinning the Process Group ID with `waitid(WNOWAIT)`

Just as we saw with worker PIDs in Chapter 5, signaling `-pid` after the main script exits carries a PID recycling hazard: if the monitor called `child.wait()` (`waitpid`) first, the kernel would reap the main script's zombie immediately, freeing `pid` to be reused for an unrelated process or process group before `kill(-pid, SIGKILL)` ran.

POSIX `waitid(P_PID, pid, &info, WEXITED | WNOWAIT)` solves this cleanly:

- `WEXITED`: Blocks until the child process terminates.
- `WNOWAIT`: Leaves the terminated child in a zombie (unreaped) state.

While the leader remains an unreaped zombie, the kernel cannot reuse its PID or PGID. The monitor can therefore:

1. Wait for the leader to exit via `waitid(..., WEXITED | WNOWAIT)`.
2. Send `SIGKILL` to `pid` and `-pid` (`signal_group`), cleaning up any lingering processes in the group while `pid` is still pinned.
3. Finally call `child.wait()` to reap the zombie and collect its exit status.

### 3. Preventing Descriptor Leaks with `close_range(2)`

Inside `omvm __worker`, `libkrun`'s C code opens file descriptors for disk images (`overlay.img`, `storage.img`), vsock sockets, and hypervisor devices without setting `FD_CLOEXEC`. If the worker spawned user action scripts directly, any background daemon started by an action (such as a detached `omvm forward` session) would inherit those open descriptors and hold the VM's disks and sockets open even after the VM stopped.

To prevent descriptor leaks, the worker spawns a short-lived helper binary, `omvm __action_monitor`, which closes every file descriptor `>= 3` while still single-threaded before executing the action script. On Linux 5.9+, `close_range(3, u32::MAX, 0)` closes all of them in a single system call; on macOS (or older Linux kernels), it iterates over `/dev/fd` (or `/proc/self/fd`) and closes each descriptor.

## 9.2 Architecture and Communication Channels

```mermaid
sequenceDiagram
    participant Guest as Guest (guest/omvm-action)
    participant Worker as Worker (src/action/mod.rs)
    participant Monitor as Helper (omvm __action_monitor)
    participant Script as Host Script (~/.config/omvm/actions/NAME)
    participant CLI as Host CLI (omvm action list/cancel)

    Note over Guest,Worker: Connection 1: Action Request (vsock:6004 -> action.sock)
    Guest->>Worker: REQUEST_VERSION\0TOKEN\0NAME\0ARGC\0ARGS...\0CONTEXT...\0\0LEN\0 + stdin
    Worker->>Monitor: spawn (stdin=control socket, stdout/stderr=guest connection)
    Worker->>Monitor: Write stdin bytes over control socket
    Monitor->>Script: close_inherited_fds(), then spawn in new process group
    Script-->>Guest: stdout and stderr stream directly over Connection 1
    CLI-->>Worker: (Optional) list or cancel TOKEN over actctl.sock
    Guest-->>Worker: (Optional) On Ctrl-C, send CANCEL_VERSION\0TOKEN\0 on a new connection
    Worker-->>Monitor: (On cancel) shutdown write half of control socket
    Monitor->>Script: Wait (WNOWAIT) -> SIGTERM/SIGKILL process group -> wait()
    Monitor-->>Worker: Exit code (0..255, 130 on cancel, 124 on timeout)
    Worker-->>Guest: Close Connection 1 (EOF)

    Note over Guest,Worker: Connection 2: Status Query
    Guest->>Worker: STATUS_VERSION\0TOKEN\0
    Worker-->>Guest: "<exit-code>\n" and close
```

Two Unix sockets are involved on the host:

- `<VM>/action.sock` (mapped to guest vsock port 6004): Accepts guest requests, capped at `MAX_RUNNING` (4) concurrent actions.
- `<VM>/actctl.sock` (host-only, never mapped into the guest): Serves `omvm action list NAME` and `omvm action cancel NAME ID` (`src/action/control.rs`). Because it uses a separate listener, listing and canceling actions always work even when all 4 guest execution slots are busy.

## 9.3 Protocol v4 and the Two-Connection Design (`src/action/protocol.rs`)

```rust
// src/action/protocol.rs
pub const REQUEST_VERSION: &str = "omvm-action/4";
pub const STATUS_VERSION: &str = "omvm-action-status/4";
pub const CANCEL_VERSION: &str = "omvm-action-cancel/4";
/// The context the guest may set; the rest is dropped. The host sets `OMVM_VM`.
pub const CONTEXT: [&str; 8] = [
    "OMVM_PWD",
    "OMVM_UID",
    "OMVM_GID",
    "OMVM_GIT_ROOT",
    "OMVM_GIT_BRANCH",
    "OMVM_GIT_HEAD",
    "OMVM_GIT_REMOTE",
    "OMVM_GIT_REMOTE_URL",
];
/// The header and stdin together.
pub const MAX_REQUEST: usize = 1 << 20;
```

Why does a normal action call use two separate connections—one for the request and output stream, and a second (`STATUS_VERSION`) to fetch the exit code by `TOKEN`?

1. Zero-copy output streaming without framing:
   Once the worker reads the request header and `stdin` from the first connection, it passes duplicates of that socket descriptor directly to `__action_monitor` as `stdout` and `stderr`. The host script writes straight to the connection, and closing the connection signals EOF. Multiplexing the exit status onto the same connection would require chunked framing and extra copying in the worker.
2. Avoiding `libkrun` vsock reset stalls (`socat` `nofork`):
   In `guest/omvm-action`, each connection invokes `socat` with `nofork`:

```sh
# guest/omvm-action
connect() {
    mode=$1
    shift
    OMVM_ACTION_IO=$mode OMVM_ACTION_MESSAGE=$message OMVM_ACTION_TOKEN=$token \
        exec "$@" socat -d0 "VSOCK-CONNECT:2:$ACTION_PORT" "EXEC:$STAGE/bin/omvm-action,nofork" 4>&1
}
```

When a host closes a vsock connection while the guest still has unread bytes (and credit reaches zero), `libkrun` can reset the connection, after which the Linux guest kernel's vsock driver never reports the socket as writable (`POLLOUT`) again. Normal `socat` (which runs a bidirectional `select`/`poll` loop) hangs waiting for `POLLOUT`. With `nofork`, `socat` binds the vsock descriptor directly to `stdin`/`stdout` and `exec`s `omvm-action` in `send` mode, which performs a simple blocking write of `$OMVM_ACTION_MESSAGE` followed by `exec cat >&4` to read until EOF. Once EOF is reached, a fresh second connection (`connect status`) reliably retrieves the single-line exit code.

Notice also how `read_request` filters environment variables: only the 8 `OMVM_*` keys in `CONTEXT` are accepted from the guest, and `OMVM_VM` is always set by the host worker itself.

## 9.4 Token State Machine and Early Cancellation (`src/action/mod.rs`)

Inside the worker, `Requests` tracks action tokens across three queues:

```rust
// src/action/mod.rs
#[derive(Default)]
struct Tokens {
    open: BTreeMap<String, Open>,
    /// Exit statuses not yet taken by clients, oldest token first.
    finished: VecDeque<(String, i32)>,
    /// Guest cancellations received before the action started, oldest token first.
    early: VecDeque<(String, Instant)>,
}

enum Open {
    /// The request's header has arrived, but its action has not started yet.
    Reserved,
    Running {
        name: String,
        /// The action monitor's control socket.
        control: UnixStream,
    },
}
```

Why is there an `early` queue in addition to `open` and `finished`?

Suppose a user runs an action in the guest and hits `Ctrl-C` almost immediately. The guest client's `INT` trap opens a new connection and sends `CANCEL_VERSION\0<token>\0`. If that small cancel packet is scheduled and processed by the worker before the first connection has finished reading `stdin` and transitioning from `Open::Reserved` to `Open::Running`, a naive lookup in `open` would miss it. By recording the token in `early` when a guest cancel arrives early, `Requests::start` immediately spots the pending cancellation and shuts down the monitor's `control` socket the moment the action starts.

Look also at how `execute` handles `stdin` before spawning `__action_monitor`:

```rust
// src/action/mod.rs
    // All of stdin before the script starts: libkrun's vsock device blocks on a
    // full host socket, which would stall every vsock connection of the VM (SSH
    // included) while the script writes output instead of reading.
    let mut input = vec![0; request.input_len];
    reader.read_exact(&mut input)?;
```

Reading all of `stdin` (capped at `MAX_REQUEST` = 1 MiB) out of the vsock stream before starting the script ensures that a script that ignores `stdin` while producing lots of output can never leave unread data sitting in the host vsock buffer and stall the VM's other vsock connections.

## 9.5 The `__action_monitor` Supervisor (`src/action/monitor.rs`)

Finally, let us trace `run` in `src/action/monitor.rs`:

```rust
// src/action/monitor.rs
pub fn run(input_len: usize, timeout: u32, path: &Path, args: Vec<OsString>) -> Result<i32> {
    if input_len > super::MAX_REQUEST {
        return Err(err("invalid action input length"));
    }
    close_inherited_fds()?;
    // A copy of stdin, the control socket: taking over fd 0 itself would need unsafe.
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut input = vec![0; input_len];
    match control.read_exact(&mut input) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(CANCELLED),
        Err(e) => return Err(e.into()),
    }
    if sys::poll(
        &mut [sys::pollfd(control.as_raw_fd(), libc::POLLIN)],
        Some(Duration::ZERO),
    )? {
        return Ok(CANCELLED);
    }

    reset_sigchld()?;
    unblock_sigterm()?;
    let (finished, notify) = UnixStream::pair()?;
    let mut command = Command::new(path);
    command
        .args(args)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| err(format!("{}: {e}", path.display())))?;
    let pid = child.id() as libc::pid_t;
    let deadline = (timeout != 0).then(|| Instant::now() + Duration::from_secs(timeout.into()));
    // WNOWAIT pins the group's ID until after the final signal. Reaping the leader
    // here instead would permit a reused ID to target an unrelated process group.
    let observed = thread::Builder::new().spawn(move || {
        let result = observe_exit(pid);
        drop(notify);
        result
    });
    let end = match &observed {
        Ok(_) => feed(child.stdin.take(), input)
            .and_then(|()| wait_for_end(control.as_fd(), finished.as_fd(), deadline)),
        Err(e) => Err(e.kind().into()),
    };
    if !matches!(end, Ok(End::Exited)) {
        signal_group(pid, libc::SIGTERM);
        thread::sleep(GRACE);
    }
    signal_group(pid, libc::SIGKILL);
    // Join before reaping: the observer must not see a recycled child ID.
    let observation: Result<()> = match observed {
        Ok(handle) => match handle.join() {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(err("action exit observer panicked")),
        },
        Err(e) => Err(e.into()),
    };
    let status = child.wait();
    observation?;
    let (end, status) = (end?, status?);
    Ok(match end {
        End::Exited => sys::status_code(status),
        End::Cancelled => CANCELLED,
        End::TimedOut => TIMED_OUT,
    })
}
```

1. `close_inherited_fds()` closes all descriptors `>= 3` inherited from `__worker`.
2. `control.read_exact(&mut input)` receives the buffered `stdin` from the worker, followed by a zero-timeout `poll` check to see if the worker has already shut down the control socket (early cancellation).
3. The script is spawned in its own process group (`command.process_group(0)`). If `input` is empty, `Stdio::null()` is used so no writer thread is needed.
4. An observer thread calls `observe_exit(pid)` (`waitid(..., WEXITED | WNOWAIT)`) and drops `notify` when the main script exits.
5. `wait_for_end` polls both `control` (which becomes readable on cancel or if `__worker` is killed with `SIGKILL`) and `finished` (which becomes readable when `notify` drops), bounded by `deadline`.
6. If the action was cancelled or timed out, `signal_group` sends `SIGTERM` to `pid` and `-pid`, waits `GRACE` (250 ms), and sends `SIGKILL`. Even on normal exit (`End::Exited`), `signal_group(pid, libc::SIGKILL)` kills any leftover children in the process group while `WNOWAIT` keeps `pid` pinned. Finally, `observed` is joined and `child.wait()` reaps the leader and returns its exit code.
