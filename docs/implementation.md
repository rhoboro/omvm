# Reading the implementation

English | [日本語](ja/implementation.md)

## libkrun and omvm

[libkrun](https://github.com/libkrun/libkrun) is the VMM: it runs vCPUs (KVM on Linux, Hypervisor.framework on macOS), manages guest memory, and emulates [virtio](https://www.kernel.org/doc/html/latest/virtio/) devices. The guest kernel comes in [libkrunfw](https://github.com/libkrun/libkrunfw). omvm passes the VM configuration to libkrun and provides the disks, networking, guest boot scripts, and host-side operations.

## Boot flow

```text
Host                                     Guest
omvm start
 └ lifecycle::start
    └ omvm __worker (vmm::worker)
       ├ configures libkrun
       ├ starts networking (NAT child, private networks)
       └ krun_vmm_run_and_exit ─────────→ libkrunfw kernel
                                           └ libkrun init
                                              └ /omvm-init (on the boot root)
                                                 ├ mounts the disks and configures the network
                                                 ├ layers the overlay on the base as the new root
                                                 └ /omvm-init services (on the new root, only if needed)
                                                    ├ /etc/hosts, SSH agent relay, start.d
                                                    └ sshd (started directly without services)
 lifecycle::start waits for SSH to answer on ssh.sock
```

When the guest powers off, libkrun exits the worker process. See [filesystem.md](filesystem.md) for the guest side.

## Terms

- virtio: a standard for virtual machine devices.
- virtio-blk: disks. A host image file becomes a guest block device.
- virtio-fs: sharing a host directory. Used for the boot root.
- virtio-net: a network interface. Frames go to the `omvm __nat` child for NAT.
- vsock: sockets between the host and guest. libkrun connects guest ports to host Unix sockets.
- user-mode NAT: relays guest traffic over ordinary host sockets. Needs no root privileges or TAP device.

See [network.md](network.md) for the network and vsock paths.

## Source code

omvm runs as several processes: the CLI, one worker per running VM (`omvm __worker`), the SSH relays (`omvm __proxy`, which starts a stopped VM, and `omvm __ssh_relay`, which the CLI uses to run `init.sh` in a running guest and to update it), one helper per running host action (`omvm __action_monitor`), and the throwaway VM that builds the base (`omvm __build`).

### CLI

- `src/main.rs`: calls the function in `src/commands.rs` for each subcommand. It is also the entry point of each internal process.
- `src/args.rs`: parses CLI arguments into typed options.
- `src/commands.rs`: coordinates VM, image and network operations and lock ordering.
- `src/commands/display.rs`: displays VM settings, VM lists and network information.
- `src/commands/remote.rs`: handles commands over SSH and the SSH `ProxyCommand`.
- `src/usage.rs`: the `omvm --help` text and the commands and options derived from it.
- `src/completion.rs`: combines those candidates with VM, image, and network names from the state directory without creating it or taking locks.

### State on disk

- `crates/omvm-sansio-model/`: VM settings, name validation, port mappings, private network addressing and host names.
- `src/vm.rs`: VM creation and the state directory.
- `src/disk.rs`: creates images, reads capacities, and swaps storage. Capacities are read from the images, not saved in the config.
- `src/base.rs`: builds the base (the Alpine minirootfs boot root and an Ubuntu image with OpenSSH and socat). It attaches an empty ext4 to a throwaway VM (`omvm __build`) and writes it as guest root, so ownership is correct on any host OS. It replaces `.base/` only on success, and `create` clones it.
  omvm renames the old base aside before publishing the new one. If interrupted between the renames, the next operation that needs the base restores the old one.
- `src/image.rs`: manages saved root systems (images).
- `src/transfer.rs`: exports VMs to stdout and imports them from stdin as tar.gz.
- `src/file.rs`: file operations that several modules share, such as replacing a file through a rename.
- `src/atomic_dir.rs`: creates and deletes VM, base, and image directories whole, through a staging or trash directory.
- `src/lock.rs`: the lifecycle and state directory locks (see [Locking](#locking)).
- `src/name.rs`: lists valid directory entries and re-exports the name checks from `omvm-sansio-model`.
- `src/network/`: private networks. `mod.rs` reads and changes `networks.conf` under the state directory lock. `sync.rs` updates `/etc/hosts` in running guests after a change.

### Running a VM

- `src/lifecycle/`: starts and stops workers from the host. Stop is requested from the outer `omvm-init` through `ctl.sock`, not SSH. When saving an image of a running VM, it freezes `overlay.img` through `freeze.sock` before copying. A VM is considered running while its worker holds the `lease` lock. `binary.rs` hard-links or copies `omvm` into `$OMVM_HOME/.bin/` for the worker and its action helpers, so replacing the installed binary does not affect a running VM.
- `src/vmm/`: the worker process that runs a VM (`omvm __worker`). `mod.rs` has the whole startup sequence and the command that launches the worker. `agent.rs` relays the guest's SSH agent requests to the host's agent. The NAT module configures and starts the `omvm __nat` child that handles guest NAT. `lan.rs` attaches the private networks' NICs and forwards their frames between workers (see [network.md](network.md#private-networks)). `omvm-init` also starts the SSH agent relay (vsock → `/run/ssh-agent.sock`) and the start.d hooks during boot, so `start` finishes once SSH answers. `SIGTERM` to the worker requests the same stop as `ctl.sock`, so the guest writes back its page cache before powering off. On macOS, when an app quits while it is off under App Background Activity, `loginwindow` sends it to a worker started over the app's SSH connection.
- `crates/omvm-libkrun/`: a safe wrapper over libkrun's C API. `dl.rs` loads shared libraries.
- `crates/omvm-nat/`: the guest's IPv4 NAT, which the `omvm __nat` child runs. `lib.rs` describes how a frame travels through it.
- `crates/omvm-sansio-netstack/`: packet codecs, IPv4 reassembly, TCP state, DNS messages and caching, without I/O.
- `crates/omvm-pin/`: a handle to the worker that a forced stop signals (see [Locking](#locking)).
- `guest/`: guest start and stop. The worker serves these from memory as `/omvm-init` on the boot root on every start. Values such as disk labels, network settings, and vsock ports are defined in Rust, and the worker writes them as variables at the top of the script. `omvm-build` runs in the throwaway VM that builds the base. `omvm-action` is the guest command that calls host actions; for `--actions` VMs, the worker passes it to `omvm-init` in a variable. `omvm-hosts` writes the private networks' names to `/etc/hosts`; `omvm-init` runs it at boot, and the CLI runs it over SSH after a change. `omvm-stats` prints resource usage; `omvm stats` runs it over SSH.
- `src/guest.rs`: embeds the scripts in `guest/` and defines what the host and they agree on: the variable names, the replies on `ctl.sock` and `freeze.sock`, and the console lines that the host reads. It also quotes words for the guest's shell and makes the guest's output printable on the host's terminal. Its tests check the scripts against these definitions.

### Reaching the guest

- `src/ssh.rs`: SSH connections from the host. The generated `ssh_config` invokes `omvm __proxy`, which starts a stopped VM without `init.sh` and then relays to `ssh.sock` (guest vsock port 22). The config directory is passed as an argument to `ProxyCommand` and the worker, so editors and other environments need no `OMVM_CONFIG_DIR`.
- `src/guest_script.rs`: guest scripts, shell scripts sent over SSH. A new VM runs `init.sh` from the config directory once. `run` runs `scripts/NAME.sh`. [recipes.md](recipes.md) has examples. Only the selected script is sent, so updates also apply to existing VMs.
- `src/action/`: host actions. In the worker, `mod.rs` receives requests from the guest (vsock → `action.sock`) and runs `actions/NAME` in the config directory through `monitor.rs`, the helper process. `path.rs` gets the scripts' `PATH` from the host user's login shell. `control.rs` lists and cancels running actions for the CLI.
- `crates/omvm-sansio-action/`: decodes guest messages and tracks tokens, cancellations and exit statuses.
- `src/sys.rs`: poll(2) for the SSH proxy, the action helper, and the private networks, buffer sizes for sockets, Unix socket calls that tolerate a closed peer on macOS, passing a descriptor to one child only, and exit statuses as a shell reports them.
- `src/wait.rs`: polling for a condition until a deadline.
- `src/parallel.rs`: runs one operation on several VMs, a few at a time.

### Reading order

1. `run` in `src/vmm/mod.rs`: everything passed to libkrun.
2. `crates/omvm-libkrun/src/lib.rs`: the libkrun function behind each setting.
3. `guest/omvm-init`: guest startup.
4. `start` in `src/lifecycle/mod.rs`: launching the worker and waiting for SSH.

Locks, image saving (freeze), host actions, and rescue can wait.

## Host action lifecycle

The worker tracks running actions by ID. The host CLI lists and cancels them through `actctl.sock`, a host-only Unix socket separate from the guest's `action.sock`. This control path does not use any of the four execution slots.

For each action, the worker launches a transient `omvm` helper. The helper closes inherited VM descriptors before running the script in its own process group, so a detached daemon cannot keep VM disks or sockets open. It watches a connection to the worker for EOF, so group cleanup still runs when the worker exits or is killed with `SIGKILL`.

See [Host actions](usage.md#host-actions) for the signals, exit statuses, and timeout setting.

## Private network implementation

`network::change` updates `networks.conf` under the state directory lock and saves it as the next generation. That is all `network create` and `network delete` do. `create --network`, `update --network`/`--no-network`, and `delete` change a VM's networks: they also take the VM's lifecycle lock and call `network::set`.

```text
CLI                                   Worker                           Guest
network::change (networks.conf)
 └ Change::sync (no lock)
    └ running VMs whose names change ─ SSH ───────────────────→ omvm-hosts
                                      lan::start
                                       ├ adds a socket pair per NIC to libkrun
                                       ├ notifies the peers over net.sock
                                       ├ starts the omvm-lan thread
                                       └ passes NICs, names, generation as variables → omvm-init
```

`Change` holds the settings before and after. `sync` runs after the locks are released, so it can wait for VMs that are still starting.

The worker picks the NICs from `networks.conf` at boot. Only stopped VMs can change networks, so a running VM's NICs never change.

`sync::record_boot` after boot and `sync::update` after pushing new names record the generation of the names in each guest. `network::set` collects the generations of affected running guests. `Networks::set` uses them to decide which addresses can be reused.

See [network.md](network.md#private-networks) for frame forwarding, how names are written, and generations.

## Locking

Changes to a VM are serialized by its lifecycle lock. Before releasing the lifecycle lock to run `init.sh`, omvm locks the VM directory. A plain `stop` and `image create` are refused while provisioning holds that lock. `stop -f` and `delete -f` can interrupt `init.sh`. `update` parses its arguments, takes the lock, checks that the VM is stopped, and applies the changes. Each disk is checked and converted on a working copy, one at a time, and replaces the original on success. When changing several disks, completed changes are kept if a later step fails. The other settings and then the networks are saved separately after the disk changes, so a failure in a later step does not revert the earlier ones. `update` reports disk resizes already applied if a later step fails. Changing only disks does not rewrite the config.

Only the worker holds its VM's `lease` lock. The launcher empties the lease before spawning the worker, the worker writes its PID there, and the lease is closed on exec, so helpers do not inherit it. A forced stop takes a handle to that PID (its procfs directory on Linux, the PID and its generation on macOS), checks that the lease is still held, and signals through the handle. If the lease is still held, the worker was alive when the handle was taken, so the handle refers to the worker. A handle to a process that has exited signals nothing, even if its PID has been reused. On Linux, `/proc` may count PIDs in a different namespace from the worker's, so the stop also checks that the process behind the handle is the worker, and fails if it is not: its command line must be `__worker VM_DIR LEASE_FD CONFIG_DIR`, the form of every release, and its descriptor `LEASE_FD` must be the lease file. A worker keeps that descriptor for its whole life. This guards against mistaking a process, not against a process of the same user posing as a worker, which could signal the worker anyway.

State shared between VMs (the base and images) is guarded by a single state directory lock. Disk preparation in `create`, and saving and deleting images, take it, so an image is not deleted while being copied.

Functions that commands call while holding the lifecycle lock or the state directory lock take its guard (`lock::LifecycleGuard` or `lock::StateGuard`) as an argument, so calling them without the lock does not compile.
