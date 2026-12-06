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
       ├ starts networking (gvproxy, private networks)
       └ krun_start_enter ──────────────→ libkrunfw kernel
                                           └ libkrun init
                                              └ /omvm-init (on the boot root)
                                                 ├ layers the overlay on the base as the new root
                                                 └ /omvm-init services (on the new root)
                                                    ├ /storage, network, start.d
                                                    └ sshd
 lifecycle::start waits for SSH to answer on ssh.sock
```

When the guest powers off, libkrun exits the worker process. See [filesystem.md](filesystem.md) for the guest side.

## Terms

- virtio: a standard for virtual machine devices.
- virtio-blk: disks. A host image file becomes a guest block device.
- virtio-fs: sharing a host directory. Used for the boot root.
- virtio-net: a network interface. Frames go to gvproxy.
- vsock: sockets between the host and guest. libkrun connects guest ports to host Unix sockets.
- user-mode NAT: relays guest traffic over ordinary host sockets. Needs no root privileges or TAP device.

See [network.md](network.md) for the network and vsock paths.

## Source code

omvm runs as several processes: the CLI, one worker per running VM (`omvm __worker`), the SSH relay (`omvm __proxy`), and one helper per running host action (`omvm __action_monitor`).

### CLI

- `src/main.rs`: calls the function in `src/commands.rs` for each subcommand. It is also the entry point of each internal process.
- `src/args.rs`: parses CLI arguments into typed options.
- `src/commands.rs`: the logic of each subcommand.

### State on disk

- `src/config.rs` / `src/vm.rs`: the former handles saved settings; the latter, VM creation and the state directory.
- `src/disk.rs`: creates images, reads capacities, and swaps storage. Capacities are read from the images, not saved in the config.
- `src/base.rs`: builds the base (the Alpine minirootfs boot root and an Ubuntu image with OpenSSH and socat). It attaches an empty ext4 to a throwaway VM (`omvm __build`) and writes it as guest root, so ownership is correct on any host OS. It replaces `.base/` only on success, and `create` clones it.
  omvm renames the old base aside before publishing the new one. If interrupted between the renames, the next operation that needs the base restores the old one.
- `src/image.rs`: manages saved root systems (images).
- `src/atomic_dir.rs`: creates and deletes VM, base, and image directories whole, through a staging or trash directory.
- `src/lock.rs`: the lifecycle and state directory locks (see [Locking](#locking)).
- `src/name.rs`: validates VM, image, script, and action names.
- `src/network/`: private networks. `mod.rs` reads and changes `networks.conf` under the state directory lock, assigns subnets and addresses, and builds each guest's names. `sync.rs` updates `/etc/hosts` in running guests after a change.

### Running a VM

- `src/lifecycle/`: starts and stops workers from the host. Stop is requested from the outer `omvm-init` through `ctl.sock`, not SSH. When saving an image of a running VM, it freezes `overlay.img` through `freeze.sock` before copying. A VM is considered running while its worker holds the `lease` lock. `pin/` identifies the worker that a forced stop signals (see [Locking](#locking)).
- `src/vmm/`: the worker process that runs a VM (`omvm __worker`). The worker and its action helpers run `omvm` hard-linked or copied into the VM directory, so replacing the installed binary does not affect a running VM. `mod.rs` has the whole startup sequence and the command that launches the worker, `libkrun.rs` is a safe wrapper over libkrun's C API, and `dl.rs` loads shared libraries. `net/` configures and starts gvproxy for the guest's NAT. `lan.rs` attaches the private networks' NICs and forwards their frames between workers (see [network.md](network.md#private-networks)). `omvm-init` also starts the SSH agent relay (vsock → `/run/ssh-agent.sock`) and the start.d hooks during boot, so `start` finishes once SSH answers.
- `guest/`: guest start and stop. The worker serves these from memory as `/omvm-init` on the boot root on every start. Values such as disk labels, network settings, and vsock ports are defined in Rust, and the worker writes them as variables at the top of the script. `omvm-build` runs in the throwaway VM that builds the base. `omvm-action` is the guest command that calls host actions; for `--actions` VMs, the worker passes it to `omvm-init` in a variable. `omvm-hosts` writes the private networks' names to `/etc/hosts`; `omvm-init` runs it at boot, and the CLI runs it over SSH after a change.
- `src/guest.rs`: embeds the scripts in `guest/` and defines what the host and they agree on: the variable names, the replies on `ctl.sock` and `freeze.sock`, and the console lines that the host reads. Its tests check the scripts against these definitions.

### Reaching the guest

- `src/ssh.rs`: SSH connections from the host. The generated `ssh_config` invokes `omvm __proxy`, which starts a stopped VM without `init.sh` and then relays to `ssh.sock` (guest vsock port 22). The config directory is passed as an argument to `ProxyCommand` and the worker, so editors and other environments need no `OMVM_CONFIG_DIR`.
- `src/guest_script.rs`: guest scripts, shell scripts sent over SSH. A new VM runs `init.sh` from the config directory once. `run` runs `scripts/NAME.sh`. `config/` holds examples. Only the selected script is sent, so updates also apply to existing VMs.
- `src/action/`: host actions. In the worker, `mod.rs` receives requests from the guest (vsock → `action.sock`) and runs `actions/NAME` in the config directory through `monitor.rs`, the helper process. `control.rs` lists and cancels running actions for the CLI. `protocol.rs` defines what the guest and the host send.
- `src/sys.rs`: poll(2) for the SSH proxy and the action helper, and Unix socket calls that tolerate a closed peer on macOS.

### Reading order

1. `run` in `src/vmm/mod.rs`: everything passed to libkrun.
2. `src/vmm/libkrun.rs`: the libkrun function behind each setting.
3. `guest/omvm-init`: guest startup.
4. `start` in `src/lifecycle/mod.rs`: launching the worker and waiting for SSH.

Locks, image saving (freeze), host actions, and rescue can wait.

## Host action lifecycle

The worker tracks running actions by ID. The host CLI lists and cancels them through `actctl.sock`, a host-only Unix socket separate from the guest's `action.sock`. This control path does not use any of the four execution slots.

For each action, the worker launches a transient `omvm` helper. The helper closes inherited VM descriptors before running the script in its own process group, so a detached daemon cannot keep VM disks or sockets open. It watches a connection to the worker for EOF, so group cleanup still runs when the worker exits or is killed with `SIGKILL`.

See [Host actions](usage.md#host-actions) for the signals, exit statuses, and timeout setting.

## Private network implementation

`Networks::change` updates `networks.conf` under the state directory lock and saves it as the next generation. That is all `network create` and `network delete` do. `create --network`, `update --network`/`--no-network`, and `delete` change a VM's networks: they also take the VM's lifecycle lock and call `Networks::set`.

```text
CLI                                   Worker                           Guest
Networks::change (networks.conf)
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

`sync::record_boot` after boot and `sync::update` after pushing new names record the generation of the names in each guest. `Networks::set` uses it to reuse addresses that VMs left.

See [network.md](network.md#private-networks) for frame forwarding, how names are written, and generations.

## Locking

Changes to a VM are serialized by its lifecycle lock. Before releasing the lifecycle lock to run `init.sh`, omvm locks the VM directory. A plain `stop` and `image create` are refused while provisioning holds that lock. `stop -f` and `delete -f` can interrupt `init.sh`. `update` parses its arguments, takes the lock, checks that the VM is stopped, and applies the changes. Each disk is checked and converted on a working copy, one at a time, and replaces the original on success. When changing several disks, completed changes are kept if a later step fails. The other settings are saved separately after the disk changes, so a failure there does not revert them. `update` reports disk resizes already applied if a later step fails. Changing only disks does not rewrite the config.

Only the worker holds its VM's `lease` lock. The launcher empties the lease before spawning the worker, the worker writes its PID there, and the lease is closed on exec, so helpers do not inherit it. A forced stop takes a handle to that PID (its procfs directory on Linux, the PID and its generation on macOS), checks that the lease is still held, and signals through the handle. If the lease is still held, the worker was alive when the handle was taken, so the handle refers to the worker. A handle to a process that has exited signals nothing, even if its PID has been reused. On Linux, `/proc` may count PIDs in a different namespace from the worker's, so the stop also checks that the process behind the handle is the worker, and fails if it is not: its command line must be `__worker VM_DIR LEASE_FD CONFIG_DIR`, the form of every release, and its descriptor `LEASE_FD` must be the lease file. A worker keeps that descriptor for its whole life. This guards against mistaking a process, not against a process of the same user posing as a worker, which could signal the worker anyway.

State shared between VMs (the base and images) is guarded by a single state directory lock. Disk preparation in `create`, and saving and deleting images, take it, so an image is not deleted while being copied.

Functions that commands call while holding the lifecycle lock or the state directory lock take its guard (`lock::LifecycleGuard` or `lock::StateGuard`) as an argument, so calling them without the lock does not compile.
