# One More VM Internals

English | [日本語](../ja/omvm_internals/README.md)

This book explains the design and implementation of One More VM (`omvm`), a small virtual machine manager for local development, accompanied by excerpts from the source code.

`omvm` runs on Linux (KVM) and macOS (Hypervisor.framework on Apple silicon) and boots an Ubuntu virtual machine. Its only external crate dependency is `libc` for raw system calls. It runs no resident management daemon and no external network proxy; everything is built into a single executable binary and a handful of shell scripts.

Throughout these chapters, we trace how the Rust workspace (the root package alongside the `omvm-sansio-action`, `omvm-libkrun`, `omvm-sansio-model`, `omvm-nat`, `omvm-pin`, and `omvm-sansio-netstack` crates) and the guest shell scripts work together to implement virtualization, layered filesystems, user-space TCP/IP NAT, private networking, process supervision, and concurrency control. Each chapter opens with the relevant systems programming background—covering operating system primitives, Linux kernel subsystems, and networking protocols—so that readers do not need to be seasoned systems programmers to follow the code.

## Chapters

1. [Chapter 1: Architecture Overview — Designing a Daemonless VM Manager](01-architecture.md)
   - Goals and design principles of `omvm`
   - Workspace layout and virtualization fundamentals (hypervisors, VMMs, libkrun, virtio devices)
   - Multi-process architecture from a single binary (eight execution roles)
   - Layout of the state directory (`$OMVM_HOME`) and data lifetimes
2. [Chapter 2: The VMM Worker and Dynamic Library Loading — `src/vmm/` and `crates/omvm-libkrun`](02-vmm-and-ffi.md)
   - Runtime dynamic loading of shared libraries (`dlopen`, `dlsym`, `dladdr`)
   - Safe C API wrapper and context setup in `omvm-libkrun`
   - Kernel command line and injecting variables into guest bootstrap scripts
   - Hypervisor entitlements and the linker wrapper on macOS
3. [Chapter 3: Guest Bootstrap and the Layered Filesystem — `guest/omvm-init`](03-guest-boot-and-filesystem.md)
   - How OverlayFS, mount namespaces (`unshare -m`), and `pivot_root` work
   - Two-stage root architecture: the Alpine boot root and the Ubuntu system root
   - Overlapping disk mounts and static network setup
   - Switching roots with `pivot_root`, starting services, and clean shutdown
4. [Chapter 4: The Base System, Sparse Disks, and Image Management — `src/base.rs`, `src/base_build.rs`, `src/disk.rs`, `src/image.rs`, `src/atomic_dir.rs`](04-base-disks-and-images.md)
   - Sparse files, copy-on-write clones (`clonefile` / `reflink`), and hard links
   - Atomic directory operations and self-healing recovery via staging and rename
   - Building the Ubuntu base image inside a throwaway VM (`omvm __build`)
   - Fast disk creation from templates and live image snapshots with `fsfreeze`
5. [Chapter 5: Locking and Process Lifecycle Management — `src/lock.rs`, `src/lifecycle/`, `crates/omvm-pin`](05-locks-and-lifecycle.md)
   - Advisory file locks with `flock(2)` and controlling descriptor inheritance
   - Compile-time proof that a lock is held (`StateGuard` and `LockedVm`)
   - Pinning running binaries in `.bin/` and garbage collection
   - Single-connection SSH readiness probing and race-free forced termination (`pidfd` and `audit_token_t` in `omvm-pin`)
6. [Chapter 6: Networking Overview and Private Networks — `src/vmm/nat.rs`, `src/vmm/lan.rs`, `src/network/`](06-networking.md)
   - User-mode NAT, connected Unix datagram socket pairs, jumbo MTU, and TSO
   - Spawning the `omvm __nat` child, the readiness pipe, and lifetime synchronization
   - Private network address assignment and generation tracking (`networks.conf`)
   - The in-worker L2 frame switch (`omvm-lan`) and live `/etc/hosts` synchronization
7. [Chapter 7: The Built-in IPv4 NAT Stack — `crates/omvm-nat`](07-builtin-nat.md)
   - Fundamentals of a user-space TCP/IP stack (checksums, fragmentation, TCP state machine, congestion control)
   - The single-threaded `poll` loop and guest frame output (ACK coalescing and backpressure)
   - Terminating TCP connections, NewReno congestion control, and out-of-order buffering
   - UDP mappings, unprivileged ICMP Echo sockets, and forwarding Linux `IP_RECVERR` error queues
   - The gateway DNS resolver (`/etc/hosts` lookup, TTL caching, and macOS `mDNSResponder` integration)
8. [Chapter 8: SSH over vsock and Guest Scripts — `src/ssh.rs`, `src/guest_script.rs`](08-ssh-and-guest-scripts.md)
   - `AF_VSOCK` (Virtual Sockets) and OpenSSH `ProxyCommand`
   - On-demand auto-start for stopped VMs
   - Relaying the SSH connection (`relay_ready`)
   - Querying the SSH agent binary protocol directly and serializing guest scripts
9. [Chapter 9: Host Actions and Process Group Control — `src/action/`, `guest/omvm-action`](09-host-actions.md)
   - The principle of least privilege and host-guest RPC
   - Process groups, `waitid(WNOWAIT)`, and `close_range(2)`
   - NUL-delimited protocol v4 and separate connections for the request, status query, and cancellation
   - The guest client script and process group supervision in `__action_monitor`
10. [Chapter 10: CLI Structure, System Utilities, and Performance Engineering — `src/args.rs`, `src/commands.rs`, `src/completion.rs`, `src/sys.rs`, `src/parallel.rs`](10-cli-and-performance.md)
    - Hand-written argument parsing and shell completion driven by `USAGE` as a single source of truth
    - Deadlock-free multi-VM locking and bounded parallel execution
    - Absorbing Linux and macOS syscall differences in `src/sys.rs`
    - Engineering for millisecond latency and lessons from rejected experiments

## Reading the Source

To go straight to the code, start with these:

1. `run` in `src/vmm/mod.rs`: everything passed to libkrun.
2. `crates/omvm-libkrun/src/lib.rs`: the libkrun function behind each setting.
3. `guest/omvm-init`: guest startup.
4. `start` in `src/lifecycle/mod.rs`: launching the worker and waiting for SSH.

## Source Code Map

| Crate / Module | Primary Responsibility | Chapters |
| --- | --- | --- |
| `src/main.rs` | Entry point; dispatches internal roles and user subcommands | 1, 10 |
| `crates/omvm-libkrun/src/dl.rs` | Thin wrapper around `dlopen`, `dlsym`, and `dladdr` | 2 |
| `crates/omvm-libkrun/src/lib.rs` | Safe wrapper over `libkrun`'s C API and version verification | 2 |
| `src/vmm/mod.rs` | VM worker (`__worker`) and base builder (`__build`) setup | 2 |
| `src/guest.rs` | Embedded guest scripts, variable injection, shell quoting, protocol constants | 2, 3 |
| `scripts/link-sign.sh` | macOS linker wrapper and ad-hoc Hypervisor entitlement signing | 2 |
| `guest/omvm-init` | Guest init: disk mounts, OverlayFS, `pivot_root`, services, and shutdown | 3 |
| `src/atomic_dir.rs` | Atomic directory creation, replacement, and deletion via staging and trash | 4 |
| `src/file.rs` | Atomic file replacement (`replace` / `save`) and file identity comparison | 4 |
| `src/base_build.rs`, `guest/omvm-build` | Building the Ubuntu base image and pruning the Alpine boot root | 4 |
| `src/disk.rs` | Creating, templating, cloning, and resizing sparse ext4 disk images | 4 |
| `src/image.rs` | Saving, listing, and deleting VM images | 4 |
| `src/transfer.rs` | Exporting VMs to stdout and importing them from stdin as tar.gz | – |
| `src/lock.rs` | State, network and lifecycle `flock` guards and blocking lock-release waits | 5 |
| `src/vm.rs`, `src/vm/create.rs`, `crates/omvm-sansio-model/src/config.rs`, `src/name.rs` | VM directory layout, configuration parsing, and name validation | 1, 4, 5 |
| `src/lifecycle/binary.rs` | Linking running worker binaries into `.bin/` and sweeping stale ones | 5 |
| `src/lifecycle/mod.rs` | Starting, stopping, freezing VMs, and handing off provisioning locks | 5 |
| `crates/omvm-pin/` | Race-free worker process handles on Linux (`pidfd`) and macOS (`audit_token_t`) | 5 |
| `src/vmm/nat.rs` | Spawning and synchronizing the `omvm __nat` child process | 6 |
| `crates/omvm-sansio-model/src/network.rs`, `src/network/`, `guest/omvm-hosts` | Private network configuration and `/etc/hosts` synchronization | 6 |
| `src/vmm/lan.rs` | In-worker L2 frame router thread (`omvm-lan`) for private networks | 6 |
| `crates/omvm-nat/` | Built-in user-mode IPv4 NAT (ARP, IPv4, TCP, UDP, ICMP, DNS) | 7 |
| `crates/omvm-sansio-netstack/` | Sans-I/O packet processing, TCP state and DNS cache | 7 |
| `src/ssh.rs` | Generating `ssh_config`, proxying (`__proxy` / `__ssh_relay`), agent checks | 8 |
| `src/vmm/agent.rs` | Filtering relay from the guest to the host's SSH agent | 8 |
| `src/guest_script.rs` | Running `init.sh` and `omvm run` scripts over SSH under a setup lock | 8 |
| `crates/omvm-sansio-action/`, `src/action/`, `guest/omvm-action` | Host action server, wire protocol, monitor process, and guest client | 9 |
| `src/args.rs`, `src/completion.rs` | CLI argument parser and shell completion generator | 10 |
| `src/commands.rs` | Top-level subcommand orchestration | 10 |
| `src/sys.rs`, `src/wait.rs`, `src/parallel.rs` | Syscall helpers, polling loops, and bounded thread-pool mapping | 5, 6, 10 |
