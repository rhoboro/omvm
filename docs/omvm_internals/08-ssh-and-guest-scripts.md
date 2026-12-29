# Chapter 8: SSH over vsock and Guest Scripts — `src/ssh.rs`, `src/guest_script.rs`

English | [日本語](../ja/omvm_internals/08-ssh-and-guest-scripts.md)

Every interactive login (`omvm ssh`), command execution (`omvm exec`), file transfer (`omvm cp`), temporary port forward (`omvm forward`), guest script (`omvm run`), and external editor connection (such as Zed) runs over OpenSSH and `virtio-vsock`.

This chapter examines `src/ssh.rs` and `src/guest_script.rs`, covering how OpenSSH `ProxyCommand` auto-starts stopped VMs, how `relay_buffered` prevents `libkrun` 1.x vsock stalls when an SSH client is suspended, how `omvm` queries the SSH agent binary protocol directly, and how guest scripts are serialized inside the VM.

## 8.1 Background: OpenSSH `ProxyCommand` and `AF_VSOCK` Flow Control

### 1. OpenSSH `ProxyCommand`

Normally, `ssh user@host` resolves `host` via DNS or `/etc/hosts` and opens a TCP connection to port 22. When a `ProxyCommand` is configured for a host, OpenSSH skips network resolution and `connect(2)` altogether: instead, it spawns the specified command as a child process and speaks the SSH protocol directly over that child's `stdin` and `stdout` pipes.

`omvm` generates a dedicated `$OMVM_HOME/<VM>/ssh_config` file for each VM. Once the user adds `Include ~/.local/share/omvm/*/ssh_config` to `~/.ssh/config`, running `ssh <VM>.omvm` or opening `ssh://<VM>.omvm/...` in Zed invokes `omvm __proxy`, which bridges OpenSSH's pipes to `<VM>/ssh.sock` (mapped to guest vsock port 22).

### 2. `libkrun` 1.x vsock Multiplexing and the Head-of-Line Stall Problem

Relaying bytes between `stdin`/`stdout` and a Unix domain socket (`<VM>/ssh.sock`) looks trivial at first glance. However, a naive blocking read/write loop triggers a subtle bug in the `virtio-vsock` implementation of `libkrun` 1.x. `libkrun` 2.0 does not have it, but VMs started by omvm 0.6.0 or earlier keep their `libkrun` 1.x worker until they stop, so the relay still avoids it.

All vsock connections for a VM—multiple SSH sessions, `ctl.sock`, `freeze.sock`, and `action.sock`—share a single underlying `virtio-vsock` rx/tx virtqueue pair between the guest and `libkrun`.

Suppose a user runs `omvm ssh myvm`, starts a command that prints a stream of output, and presses `Ctrl-Z` (`SIGTSTP`) to suspend the `ssh` client in their terminal:

1. The suspended `ssh` process stops reading from its `ProxyCommand` pipe.
2. If `omvm __proxy` shares `ssh`'s process group, it also receives `SIGTSTP` and stops. Even if it did not stop, a blocking `write` to `stdout` would stall as soon as the pipe buffer filled up, so `__proxy` would stop reading from `<VM>/ssh.sock`.
3. The host kernel's receive buffer for `<VM>/ssh.sock` fills up.
4. `libkrun`'s vsock worker blocks trying to write to `<VM>/ssh.sock`, which stalls the entire `virtio-vsock` queue for the VM—freezing every other SSH session and even preventing `omvm stop` (`ctl.sock`) from reaching the guest.

Section 8.3 shows how `relay_ready` and `relay_buffered` prevent this stall.

## 8.2 Per-VM `ssh_config` Generation and Invoking OpenSSH (`src/ssh.rs`)

Let us examine `config()` in `src/ssh.rs`:

```rust
// src/ssh.rs
fn config(vm: &Vm, config_dir: &Path) -> Result<String> {
    let alias = vm.ssh_alias();
    let executable = ssh_path(&invoked_executable()?)?;
    let state = ssh_path(vm.state())?;
    let config_dir = ssh_path(config_dir)?;
    let name = vm.name();
    let known = ssh_path(&vm.dir().join("known_hosts"))?;
    let key = ssh_path(&vm.client_key())?;
    let user = base::USER;
    Ok(format!(
        "Host {alias}
    User {user}
    ProxyCommand \"{executable}\" __proxy \"{state}\" \"{config_dir}\" {name}
    IdentityFile \"{key}\"
    IdentitiesOnly yes
    PreferredAuthentications publickey
    Ciphers ^aes128-gcm@openssh.com,aes256-gcm@openssh.com
    KexAlgorithms -ecdh-sha2-nistp256
    ForwardAgent no
    StrictHostKeyChecking yes
    HostKeyAlias {alias}
    UserKnownHostsFile \"{known}\"
    GlobalKnownHostsFile /dev/null
"
    ))
}
```

Every directive in this block serves a specific purpose:

- Self-contained `ProxyCommand` paths:
  GUI editors like Zed often launch `ssh` without the user's shell environment (`OMVM_HOME`, `OMVM_CONFIG_DIR`, or `~/.cargo/bin` on `PATH`). Baking the absolute paths of `executable`, `state`, and `config_dir` into `ProxyCommand` ensures `ssh <VM>.omvm` works from any environment.
  Note that `invoked_executable()` finds `argv[0]` on `PATH` without resolving symlinks (unlike `std::env::current_exe()`). On Linux or Homebrew, `current_exe()` resolves to a versioned Cellar path (e.g., `/opt/homebrew/Cellar/omvm/0.4.1/bin/omvm`) that disappears after `brew upgrade`, whereas preserving `/opt/homebrew/bin/omvm` keeps stopped VMs' `ssh_config` files working across upgrades.
- Pinned host keys without polluting `~/.ssh/known_hosts`:
  `omvm create` generates both the client key (`id_ed25519`) and the guest's host key (`ssh_host_ed25519_key`), writing the public host key into `<VM>/known_hosts`. Setting `StrictHostKeyChecking yes` and `UserKnownHostsFile "<VM>/known_hosts"` verifies the host key strictly on first login with zero prompts, and deleting and recreating a VM with the same name never triggers a "REMOTE HOST IDENTIFICATION HAS CHANGED" error in the user's global `~/.ssh/known_hosts`.
- Prioritizing AES-GCM (`Ciphers ^aes128-gcm@openssh.com,...`):
  OpenSSH defaults to `chacha20-poly1305@openssh.com` first, but on Apple silicon and modern x86_64 CPUs with hardware AES instructions, `aes128-gcm` is significantly faster for bulk transfers (`omvm cp`).
- Dropping `ecdh-sha2-nistp256` (`KexAlgorithms -ecdh-sha2-nistp256`):
  macOS's `/etc/ssh/crypto.conf` sets `KexAlgorithms ^ecdh-sha2-nistp256`, so `ssh <VM>.omvm` negotiates it instead of a post-quantum key exchange. Removing it restores OpenSSH's default order: `mlkem768x25519-sha256` from OpenSSH 10.0, `sntrup761x25519-sha512` on 9.x. Prepending `mlkem768x25519-sha256` instead would make older clients reject the config as an unknown algorithm. `omvm ssh`, `run`, and `cp` pass `-F`, so they never read `/etc/ssh`.
- `ForwardAgent no`:
  Instead of forwarding the SSH agent over individual SSH sessions, `omvm`'s `--ssh-agent` option exposes the host agent on a dedicated vsock port (`6001` -> `/run/ssh-agent.sock`), making it available to `start.d` hooks and containers even when no SSH session is open.

Next, look at how `scp` and `client` construct the OpenSSH command:

```rust
// src/ssh.rs
pub fn scp(vm: &Vm, host: &str, guest: &str, upload: bool) -> Command {
    let mut cmd = client("scp", vm);
    let guest = format!("{}:{guest}", vm.ssh_alias());
    let (from, to) = if upload {
        (host, &*guest)
    } else {
        (&*guest, host)
    };
    if scp_has_sftp_options() {
        cmd.args(["-X", "buffer=261120", "-X", "nrequests=128"]);
    }
    cmd.args(["-r", "--", from, to]);
    cmd
}

/// Whether scp has `-X`, which older OpenSSH, such as Ubuntu 22.04's, rejects.
fn scp_has_sftp_options() -> bool {
    // Without arguments, scp prints its usage.
    Command::new("scp")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stderr).contains("[-X "))
}

fn client(program: &str, vm: &Vm) -> Command {
    let mut cmd = Command::new(program);
    // OpenSSH runs ProxyCommand through $SHELL -c; avoid user login shells such as zsh.
    cmd.env("SHELL", "/bin/sh");
    cmd.arg("-F").arg(config_path(&vm.dir()));
    // ...
```

OpenSSH executes `ProxyCommand` by running `$SHELL -c "..."`. Setting `SHELL=/bin/sh` avoids loading heavy interactive shells like `zsh` or `fish` on every connection, saving several milliseconds. For `scp` (which uses the SFTP protocol under the hood in modern OpenSSH), passing `-X buffer=261120 -X nrequests=128` raises the SFTP read/write chunk size from 32 KiB to ~256 KiB and in-flight requests from 64 to 128, while `scp_has_sftp_options()` ensures compatibility with older OpenSSH releases (such as Ubuntu 22.04) that lack `-X`. Finally, `ssh::exec` calls `cmd.exec()` (`execvp`), replacing the `omvm` process in place.

## 8.3 On-Demand Auto-Start and Non-Blocking Buffered Relaying (`commands::proxy`, `relay_buffered`)

When OpenSSH spawns `omvm __proxy STATE CONFIG NAME`, `commands::proxy` runs:

```rust
// src/commands/remote.rs
pub fn proxy(state: &Path, config_dir: &Path, name: &str) -> Result<()> {
    let vm = Vm::load(state, name)?;
    let socket = vm.ssh_socket();
    // Without the lock, which unrelated commands may hold for long, for a VM that answers.
    if let Some(ready) = ssh::connect_ready(&socket) {
        return ssh::relay_ready(ready);
    }
    let guard = lock::lifecycle(state, name)?;
    // The command that held the lock may have started the VM, perhaps in rescue mode.
    if let Some(ready) = ssh::connect_ready(&socket) {
        drop(guard);
        return ssh::relay_ready(ready);
    }
    lifecycle::start(&vm, false, config_dir, &guard)?;
    drop(guard);
    ssh::relay_guest(&socket)
}
```

1. Lock-free fast path: If the VM is already up and `<VM>/ssh.sock` immediately sends its SSH banner (`ssh::connect_ready`), `proxy` enters `relay_ready` without acquiring the lifecycle lock at all.
2. Auto-start slow path: If the socket is absent or refuses the connection, `proxy` acquires the lifecycle lock `guard` and tries again, as the command that held the lock may have started the VM. If there is still no answer, `lifecycle::start` boots the VM (without running `init.sh`). A VM that is stopping by itself, such as after `SIGTERM` to its worker, still counts as running, so `start` waits for it to stop before booting it. `start` records the private network `/etc/hosts` generation at boot. `proxy` then releases the lock and relays the connection.

Now let us look at how `relay_ready` and `relay_buffered` in `src/ssh.rs` solve the `Ctrl-Z` vsock stall described in Section 8.1:

```rust
// src/ssh.rs
pub fn relay_ready(ready: Ready) -> Result<()> {
    let Ready { stream, first } = ready;
    sys::set_stream_buffers(&stream);
    // libkrun 1.x, which workers started by omvm 0.6.0 or earlier keep, stalls every vsock
    // connection of the VM while one host socket is full.
    // Out of SSH's process group, a stopped SSH (Ctrl-Z) does not stop this relay.
    // SAFETY: setpgid takes plain integers and has no memory-safety preconditions.
    unsafe { libc::setpgid(0, 0) };
    let upstream = stream.try_clone()?;
    // Unbuffered handles: SSH must see each chunk as soon as it arrives.
    let stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    thread::spawn(move || {
        let _ = relay(stdin, &upstream);
        let _ = upstream.shutdown(Shutdown::Write);
    });
    let mut stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let result = stdout
        .write_all(&first)
        .and_then(|()| relay_buffered(&stream, stdout));
    match result {
        // SSH closes the pipe once its session ends.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}
```

First, `libc::setpgid(0, 0)` moves `__proxy` into its own process group so pressing `Ctrl-Z` in the terminal suspends only `ssh`, leaving `__proxy` running.

Second, guest-to-host bytes flow through `relay_buffered`:

```rust
// src/ssh.rs
fn relay_buffered(mut from: &UnixStream, mut to: impl Write + AsRawFd) -> io::Result<()> {
    set_nonblocking(&to)?;
    let mut buf = vec![0; RELAY_CHUNK];
    let mut pending = Vec::new();
    let mut sent = 0;
    let mut open = true;
    while open || !pending.is_empty() {
        let (readable, writable) = if pending.is_empty() {
            (true, false)
        } else {
            // poll(2) skips a negative descriptor.
            let fd = if open { from.as_raw_fd() } else { -1 };
            let mut fds = [
                sys::pollfd(fd, libc::POLLIN),
                sys::pollfd(to.as_raw_fd(), libc::POLLOUT),
            ];
            sys::poll(&mut fds, None)?;
            (fds[0].revents != 0, fds[1].revents != 0)
        };
        if writable {
            sent += write_some(&mut to, &pending[sent..])?;
            if sent == pending.len() || (sent >= RELAY_CHUNK && sent * 2 >= pending.len()) {
                pending.drain(..sent);
                sent = 0;
            }
        }
        if readable {
            let n = from.read(&mut buf)?;
            open = n > 0;
            let written = if pending.is_empty() && open {
                write_some(&mut to, &buf[..n])?
            } else {
                0
            };
            if written < n {
                pending.extend_from_slice(&buf[written..n]);
                if pending.len() - sent > MAX_PENDING {
                    return Err(io::Error::other("the guest sent too much unread data"));
                }
            }
        }
    }
    Ok(())
}
```

- When `ssh` is reading normally (`pending` is empty), `relay_buffered` does not even call `poll(2)`: it blocks in `from.read(&mut buf)` and writes directly to `to`, matching the speed of a plain read/write loop.
- If `ssh` is suspended (`Ctrl-Z`) and the `to` pipe fills up, `write_some` gets `WouldBlock` and appends the unwritten bytes to `pending` in memory. While `pending` is non-empty, `relay_buffered` uses `sys::poll` to keep draining `from` (`<VM>/ssh.sock`) into `pending` while waiting for `to` to become writable (`POLLOUT`).
- Because the stream is an SSH session, the guest's `sshd` will send at most one SSH channel window (~2 MiB) before pausing to wait for an SSH `WINDOW_ADJUST` message from the client. Draining that ~2 MiB into `pending` keeps `<VM>/ssh.sock` empty and leaves the VM's other vsock connections completely unaffected. A guest that ignores the window is disconnected once `pending` exceeds `MAX_PENDING` (64 MiB).

## 8.4 Querying the SSH Agent Protocol Directly (`agent_has_keys`)

When starting a VM with `--ssh-agent`, `omvm` verifies that the host's `SSH_AUTH_SOCK` is reachable and holds at least one identity. Spawning `ssh-add -L` as a subprocess would cost a `fork` and `exec`. Instead, `agent_has_keys` speaks the SSH agent wire protocol (RFC draft-miller-ssh-agent) directly over `UnixStream`:

```rust
// src/ssh.rs
/// Queries an SSH agent socket directly with `SSH_AGENTC_REQUEST_IDENTITIES`.
fn agent_has_keys(socket: &Path) -> Result<()> {
    const REQUEST_IDENTITIES: [u8; 5] = [0, 0, 0, 1, 11];
    const IDENTITIES_ANSWER: u8 = 12;
    const TIMEOUT: Duration = Duration::from_secs(5);
    let mut stream = UnixStream::connect(socket)?;
    let _ = sys::set_read_timeout(&stream, TIMEOUT);
    let _ = sys::set_write_timeout(&stream, Some(TIMEOUT));
    stream.write_all(&REQUEST_IDENTITIES)?;
    let mut prefix = [0u8; 5];
    stream.read_exact(&mut prefix)?;
    let len = u32::from_be_bytes(prefix[0..4].try_into().unwrap());
    let mut count = [0u8; 4];
    if prefix[4] == IDENTITIES_ANSWER && len >= 5 {
        stream.read_exact(&mut count)?;
    }
    if u32::from_be_bytes(count) == 0 {
        return Err(err("the agent has no identities"));
    }
    Ok(())
}
```

It sends the 5-byte `SSH_AGENTC_REQUEST_IDENTITIES` frame (`[0, 0, 0, 1, 11]`), reads the 5-byte reply header (`length` + `SSH_AGENT_IDENTITIES_ANSWER = 12`) plus the 4-byte big-endian key `count`, and checks that `count > 0`—all in a few microseconds.

## 8.5 Running Guest Scripts Under the Setup Lock (`src/guest_script.rs`)

Both `~/.config/omvm/init.sh` and `~/.config/omvm/scripts/<NAME>.sh` (`omvm run`) are read from the host config directory at invocation time and passed to the guest over SSH as a quoted command string:

```rust
// src/guest_script.rs
fn setup_command(script: &str, args: &[String]) -> String {
    let source = format!("{PRELUDE}{script}");
    let mut command = format!(
        "exec /bin/sh -c {} omvm-setup {} {}",
        guest::quote(LOCKED),
        guest::quote(&format!("{}/setup.lock", guest::STAGE_DIR)),
        guest::quote(&source)
    );
    for arg in args {
        command.push(' ');
        command.push_str(&guest::quote(arg));
    }
    command
}

const LOCKED: &str = r#"
exec 9>"$1" || exit
flock -w 2 9 || { echo 'omvm: waiting for start.d hooks or another omvm run' >&2 && flock 9; } || exit
source=$2
shift 2
/bin/sh -c "$source" omvm-setup "$@" 9>&-
exit $?
"#;

const PRELUDE: &str = r#"
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
"#;
```

Two details in `LOCKED` prevent subtle bugs:

1. Serializing against `start.d` and concurrent `omvm run`: The outer shell opens `/run/omvm/setup.lock` on FD 9 and acquires an exclusive `flock` (printing a status message if it has to wait more than 2 seconds), preventing concurrent scripts from racing on `apt` locks or dotfile edits.
2. Closing FD 9 across the inner shell (`9>&-`): If a script starts a background daemon (such as `dockerd` in `scripts/docker.sh`) and that daemon inherited FD 9, the daemon would hold `setup.lock` forever and keep the SSH session from closing. Running the inner shell with `9>&-` and following it with `exit $?` (so the outer shell does not optimize the subshell into an `exec`) guarantees that only the outer wrapper holds the lock.
