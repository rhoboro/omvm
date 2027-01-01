# Chapter 1: Architecture Overview — Designing a Daemonless VM Manager

English | [日本語](../ja/omvm_internals/01-architecture.md)

This chapter introduces the problem One More VM (`omvm`) solves, the virtualization primitives it builds upon, and the architecture that lets it manage multiple virtual machines without a resident daemon.

## 1.1 The Development Environment `omvm` Provides

Modern software development increasingly relies on AI agents that explore codebases, install packages, and run builds and tests autonomously. To be effective, an agent needs an environment where it can freely run `sudo`, install packages with `apt`, or spin up Docker containers. Granting that freedom directly on a developer's host machine, however, risks unintended configuration changes and exposes sensitive credentials—such as a logged-in `gh` CLI session or private files in the user's home directory.

`omvm` resolves this tension by providing a small, fast virtual machine manager tailored for local development:

1. Hardware-enforced isolation: The guest runs Ubuntu in a hardware-virtualized VM. Agents and users have full `root` access and can install packages or run Docker without touching the host system.
2. Selective capability bridging: Instead of sharing everything, `omvm` bridges only what you choose. It can forward the host's SSH agent (`SSH_AUTH_SOCK`) over `vsock` for Git commit signing and pushes, and it provides "host actions" so the guest can invoke specific, user-defined scripts on the host (such as opening a pull request against `main` with `gh`) without ever receiving the underlying credentials.
3. Everyday responsiveness: Through saved images, copy-on-write disk clones, and a stripped-down boot path, creating or starting a VM takes well under a second (see [performance.md](../performance.md)). Even when an editor like Zed connects over SSH to a stopped VM and triggers an automatic boot, the delay is barely noticeable.
4. Minimalism and zero external runtime daemons: `omvm` deliberately omits support for non-Ubuntu distributions, host directory mounts, and background management daemons. Even its user-mode IPv4 NAT stack is built directly into the binary rather than relying on external helpers like `gvproxy` or `passt`.

This minimalism is immediately visible in the root `Cargo.toml`:

```toml
# Cargo.toml
[package]
name = "omvm"
version = "0.8.0"
edition.workspace = true
rust-version.workspace = true
publish.workspace = true
license.workspace = true
repository = "https://github.com/rhoboro/omvm"
description = "A small VM manager for local development"

[workspace]
members = [
    "crates/omvm-sansio-action",
    "crates/omvm-libkrun",
    "crates/omvm-sansio-model",
    "crates/omvm-nat",
    "crates/omvm-sansio-netstack",
    "crates/omvm-pin",
]

[workspace.package]
edition = "2024"
rust-version = "1.89"
publish = false
license = "MIT"

[workspace.dependencies]
libc = "=0.2.177"

[dependencies]
libc.workspace = true
omvm-sansio-action = { path = "crates/omvm-sansio-action" }
omvm-libkrun = { path = "crates/omvm-libkrun" }
omvm-sansio-model = { path = "crates/omvm-sansio-model" }
omvm-nat = { path = "crates/omvm-nat" }
omvm-sansio-netstack = { path = "crates/omvm-sansio-netstack" }
omvm-pin = { path = "crates/omvm-pin" }
```

The repository is a Cargo workspace consisting of the root `omvm` package and six internal crates (`omvm-sansio-action`, `omvm-libkrun`, `omvm-sansio-model`, `omvm-nat`, `omvm-pin`, and `omvm-sansio-netstack`). Across the entire workspace, the only external dependency is `libc`, which provides raw system call bindings and C type definitions. Command-line parsing, configuration files, thread pools, socket I/O, file locking, and the user-space TCP/IP NAT stack are all written using nothing but the Rust standard library and `libc`.

## 1.2 Background: Virtualization and VMM Fundamentals

Before diving into the Rust code, let us review how modern hardware virtualization is layered.

```mermaid
graph TD
    subgraph Host["Host OS (Linux / macOS)"]
        CLI["omvm CLI / OpenSSH"]
        Worker["omvm __worker process"]
        NatWorker["omvm __nat child process<br/>(crates/omvm-nat)"]
        subgraph VMM["libkrun (crates/omvm-libkrun)"]
            Virtio["virtio device emulation<br/>(blk / fs / net / vsock)"]
            Kernel["libkrunfw (guest Linux kernel)"]
        end
        Hypervisor["Hypervisor<br/>(Linux: KVM / macOS: Hypervisor.framework)"]
    end

    CLI <-->|Unix sockets| Worker
    NatWorker <-->|Unix datagram socket pair| VMM
    Worker --> VMM
    VMM <--> Hypervisor
```

### Hypervisors and Virtual Machine Monitors (VMMs)

Running a virtual machine involves two distinct layers:

1. The Hypervisor (KVM / Hypervisor.framework):
   A subsystem of the host OS kernel that drives hardware virtualization extensions (Intel VT-x, AMD-V, or Arm EL2). It schedules virtual CPUs (vCPUs) and maps guest physical memory. On Linux this is exposed through `/dev/kvm` (Kernel-based Virtual Machine); on macOS it is exposed through `Hypervisor.framework`. The hypervisor itself knows nothing about disks, network cards, or consoles.
2. The VMM (QEMU, Firecracker, libkrun, etc.):
   A normal user-space process on the host. It calls hypervisor APIs to allocate guest memory and run vCPU threads. Whenever the guest kernel accesses an I/O port or memory-mapped register, execution traps back from the hypervisor to the user-space VMM (a VM Exit), which emulates the attached devices.

### `libkrun` and `libkrunfw`

Rather than implementing vCPU loops and virtio queues from scratch, `omvm` uses `libkrun`, a lightweight VMM packaged as a C-callable shared library (written in Rust):

- `libkrun`: A library VMM designed to be embedded inside an application process. Calling `krun_vmm_run_and_exit` turns the calling process into the VM itself.
- `libkrunfw`: A shared library (`libkrunfw.so.6` on Linux, `libkrunfw.6.dylib` on macOS) that bundles a precompiled guest Linux kernel image. Instead of going through BIOS/UEFI and a bootloader like GRUB, `libkrun` maps the kernel directly from `libkrunfw` into guest memory and jumps straight to its entry point, bringing the kernel up in tens of milliseconds.

### `virtio` Devices and `vsock`

Older virtualization software emulated legacy physical hardware—such as an Intel e1000 NIC or an IDE controller—register by register. Modern VMMs instead use `virtio`, a standard for paravirtualized I/O devices where the guest kernel knows it is running in a VM and exchanges buffers with the VMM through shared memory ring queues (virtqueues).

`omvm` configures four types of `virtio` devices through `libkrun`:

- `virtio-fs`: Shares a host directory directly with the guest without packing it into a block image. `omvm` uses this exclusively for the read-only boot root (`<VM>/root/`).
- `virtio-blk`: Exposes host files (`base.img`, `overlay.img`, `storage.img`) to the guest as block devices (`/dev/vda`, etc.).
- `virtio-net`: Provides Ethernet network interfaces (`eth0`, `eth1`, etc.) to the guest. `libkrun` transfers Ethernet frames one by one as datagrams over a host Unix datagram socket.
- `virtio-vsock` (`AF_VSOCK`): A socket family for direct stream communication between the guest and the host. Unlike TCP/IP, `vsock` requires no IP addresses, routing tables, or Ethernet framing; endpoints are addressed by a Context ID (CID, where the host is always CID `2`) and a 32-bit port number. `libkrun` bridges guest vsock ports to Unix domain stream sockets on the host (`ssh.sock`, `ctl.sock`, etc.).

Routing SSH and control channels over `vsock` eliminates the need to allocate a unique host TCP port per VM, and allows `omvm ssh` and `omvm stop` to work identically even when a VM has IP networking (`--no-nat`) completely disabled.

## 1.3 Multi-Process Architecture in a Single Binary

Many container and VM tools rely on a long-running background daemon (like `dockerd`) that holds state in memory and services API requests from the CLI. A central daemon, however, introduces operational friction: the daemon must be started and supervised, upgrading the binary can cause version skew between the CLI and the daemon, and a daemon crash can affect every running VM.

`omvm` has no central daemon. Instead, the state directory on disk (`$OMVM_HOME`) coordinated by kernel file locks (`flock`) serves as the single source of truth, and the `omvm` executable itself assumes eight different roles depending on how it is invoked.

In `src/main.rs`, `run()` intercepts internal subcommands prefixed with `__` before dispatching normal user commands:

```rust
// src/main.rs
fn run() -> Result<i32> {
    let mut raw = std::env::args_os().skip(1);
    let Some(action) = raw.next() else {
        eprintln!("{}", usage::all());
        return Ok(2);
    };
    let action = action.to_str().ok_or("arguments must be UTF-8")?;
    if action == "__nat" {
        vmm::nat_worker(raw)?;
        return Ok(0);
    }
    if action == "__action_monitor" {
        // ...
    }
    let mut args = Args::parse(raw)?;
    // Internal commands get absolute paths: ProxyCommand from editors may run
    // without OMVM_HOME or OMVM_CONFIG_DIR, and the relay and worker need no state directory checks.
    // Keep __proxy's arguments unchanged: a stopped VM's ssh_config, written by an
    // earlier release, still invokes it.
    match action {
        "__complete" => completion::complete(&args.rest()),
        "--help" | "-h" | "help" => println!("{}", usage::all()),
        _ if matches!(args.peek(), Some("--help" | "-h")) => println!("{}", usage::help(action)),
        "--version" => println!("{} {VERSION}", env!("CARGO_PKG_NAME")),
        "completion" => completion::script(&mut args)?,
        // ... __proxy, __ssh_relay, __worker, __build ...
        _ => command(action, args)?,
    }
    Ok(0)
}
```

The roles are summarized below:

| Invocation | Lifetime | Role |
| --- | --- | --- |
| `omvm <subcommand>` | Duration of the CLI call | User-facing CLI. Acquires state or lifecycle locks, starts/stops workers, or `exec`s into `ssh`/`scp`. |
| `omvm __worker` | From VM boot until power-off | One process per running VM. Detached via `setsid`, holds an exclusive lock on `<VM>/lease`, and runs the VM via `libkrun`. |
| `omvm __nat` | From VM boot until power-off | Child of `__worker` for VMs with NAT enabled. Holds `<VM>/nat.lease` and runs the user-mode IPv4 NAT stack (`crates/omvm-nat`). |
| `omvm __build` | Duration of `omvm init` | Throwaway VM process that unpacks and provisions the pristine Ubuntu base disk (`.base/base.img`). |
| `omvm __proxy` | Duration of an SSH session | Invoked by OpenSSH `ProxyCommand` in `<VM>/ssh_config`. Boots the VM if stopped (without running `init.sh`), then relays stdio to `<VM>/ssh.sock`. |
| `omvm __ssh_relay` | Duration of an internal SSH call | Used when running `init.sh` or syncing `/etc/hosts`. Connects only to an already-running worker and never auto-starts a stopped VM. |
| `omvm __action_monitor` | Duration of one host action | Short-lived helper spawned by `__worker` per host action. Closes inherited VM descriptors and runs the action script in its own process group. |
| `omvm __complete` | Instantaneous | Invoked by the Bash/Zsh completion scripts to print completion candidates. |

Notice that `__nat` and `__action_monitor` are handled directly from `std::env::args_os()` before `Args::parse(raw)` is called. `Args::parse(raw)` requires all CLI arguments to be valid UTF-8, whereas a guest process invoking a host action can pass arbitrary byte strings (`OsString`) that `__action_monitor` forwards untouched to the host script.

### From `omvm start` to SSH

The diagram below follows these processes from `omvm start` until the guest answers over SSH:

```mermaid
sequenceDiagram
    box Host
        participant CLI as omvm start
        participant Worker as omvm __worker
        participant NAT as omvm __nat
    end
    box Guest
        participant Init as /omvm-init
        participant Sshd as sshd
    end

    CLI->>Worker: Spawn with the VM's lease
    Worker->>NAT: Spawn (if NAT is enabled)
    par
        CLI->>CLI: Wait for SSH on ssh.sock
    and
        NAT->>NAT: Bind the forwarded ports
    and
        Worker->>Worker: Load libkrun, attach disks and vsock ports
    end
    NAT-->>Worker: Ready
    Worker->>Init: krun_vmm_run_and_exit: kernel, then libkrun's init
    Init->>Init: Mount the disks, set up the network
    Init->>Init: Start the SSH relay (vsock port 22)
    Init->>Init: Mount the overlay
    Init->>Sshd: pivot_root into the overlay and start
    Sshd-->>CLI: SSH greeting through the relay and ssh.sock
    Note over Worker,Sshd: The VM runs until the guest powers off, which ends the worker
```

Chapter 2 covers the worker, Chapter 3 the guest, Chapter 5 the wait for SSH, and Chapter 6 the NAT child.

## 1.4 Layout of the State Directory (`$OMVM_HOME`)

All persistent files, locks, and runtime sockets live inside a single directory: `$OMVM_HOME` (which defaults to `~/.local/share/omvm`).

```text
$OMVM_HOME/
├── .base/                             # Pristine base cloned into new VMs (root/, base.img, versions, format)
├── .bin/<dev>-<inode>-<mtime>/omvm    # Hard-linked worker binaries pinned while VMs run
├── .templates/<disk>-<GiB>g-<ver>.img # Cached empty ext4 images for default disk sizes
├── .images/<image-name>/              # Saved VM system snapshots (omvm image create)
├── .locks/
│   ├── .state                         # State lock for .base, .images, and .templates
│   ├── .networks                      # Network lock for updates to networks.conf
│   └── <vm-name>                      # Per-VM lifecycle lock serializing state transitions
├── networks.conf                      # Private networks: subnets, member IPs, retired IPs, generation counter
└── <vm-name>/                         # Directory for an individual VM
    ├── config                         # Persisted settings (CPU, memory, port forwards, flags)
    ├── root/                          # Pruned Alpine minirootfs boot root (shared via virtio-fs)
    ├── base.img                       # Read-only Ubuntu root (hard link to .base/base.img)
    ├── overlay.img                    # Writable ext4 sparse image backing the upper layer of /
    ├── storage.img                    # Writable ext4 sparse image mounted at /storage
    ├── provisioned                    # Marker file created once init.sh succeeds
    ├── id_ed25519                     # SSH client private key for logging into this VM
    ├── guest-config/                  # Guest authorized public key (key.pub) and SSH host key pair
    ├── known_hosts                    # Dedicated known_hosts file pinning this VM's host key
    ├── ssh_config                     # OpenSSH Host block for <vm-name>.omvm
    ├── lease                          # Held exclusively by __worker; records worker PID and omvm version
    ├── nat.lease                      # Held exclusively by __nat until all forwarded ports are closed
    ├── console.log                    # Guest console output and worker stderr from the latest boot
    └── *.sock                         # Runtime Unix sockets (ssh, ctl, freeze, action, actctl, net)
```

When opening the state directory, `state_dir()` in `src/vm.rs` enforces strict ownership and permission checks:

```rust
// src/vm.rs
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
```

OpenSSH refuses to read config files or private keys if their parent directory is writable by group or others. In addition, `path.canonicalize()` resolves any symbolic links in the state path (for instance, `/var` -> `/private/var` or `/tmp` -> `/private/tmp` on macOS). Canonicalizing up front ensures that when private network workers verify the source address of incoming Unix datagrams (`from.as_pathname()`), the kernel-reported path matches the expected path byte for byte.

Similarly, `NewVm::new` checks the length of the socket paths before doing any disk work:

```rust
// src/vm/create.rs
/// macOS limits a Unix socket path to 103 bytes plus the terminating NUL.
const MAX_SOCKET_PATH: usize = 103;

impl NewVm {
    pub fn new(state: &Path, name: &str) -> Result<Self> {
        let vm = Vm::named(state, name)?.lock()?;
        if vm.dir().try_exists()? {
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
        Ok(Self(vm))
    }
}
```

The `sun_path` field of `sockaddr_un` holds at most 108 bytes on Linux and 104 bytes on macOS (103 bytes plus the terminating NUL). Checking the path of every worker socket (`<OMVM_HOME>/<vm-name>/*.sock`) at the very start of `omvm create` guarantees that the worker will not fail to bind its sockets after the disks have already been prepared.

In the next chapter, we examine how `omvm __worker` loads `libkrun` and assembles the virtual machine.
