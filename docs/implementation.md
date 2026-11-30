# Reading the implementation

English | [日本語](ja/implementation.md)

## libkrun and omvm

[libkrun](https://github.com/libkrun/libkrun) is the VMM: it runs vCPUs (KVM on Linux, Hypervisor.framework on macOS), manages guest memory, and emulates [virtio](https://www.kernel.org/doc/html/latest/virtio/) devices. The guest kernel comes in [libkrunfw](https://github.com/libkrun/libkrunfw). omvm passes the VM configuration to libkrun and provides the disks, networking, guest boot scripts, and host-side operations.

## Boot flow

```text
Host                                     Guest
omvm start
 └ runtime::start
    └ omvm __worker (vmm::worker)
       ├ configures libkrun
       ├ starts networking (passt / libslirp)
       └ krun_start_enter ──────────────→ libkrunfw kernel
                                           └ libkrun init
                                              └ /omvm-init (on the boot root)
                                                 ├ layers the overlay on the base as the new root
                                                 └ /omvm-init services (on the new root)
                                                    ├ /storage, network, start.d
                                                    └ sshd
 runtime::start waits for SSH to answer on ssh.sock
```

When the guest powers off, libkrun exits the worker process. See [filesystem.md](filesystem.md) for the guest side.

## Terms

- virtio: a standard for virtual machine devices.
- virtio-blk: disks. A host image file becomes a guest block device.
- virtio-fs: sharing a host directory. Used for the boot root.
- virtio-net: a network interface. Frames go to passt or libslirp.
- vsock: sockets between the host and guest. libkrun connects guest ports to host Unix sockets.
- user-mode NAT: relays guest traffic over ordinary host sockets. Needs no root privileges or TAP device.

See [network.md](network.md) for the network and vsock paths.

## Source code

- `src/main.rs`: calls the function in `src/commands.rs` for each subcommand.
- `src/args.rs`: parses CLI arguments into typed options.
- `src/commands.rs`: the logic of each subcommand.
- `src/config.rs` / `src/vm.rs`: the former handles saved settings; the latter, VM creation and the state directory.
- `src/lock.rs`: the lifecycle and state directory locks (see [Locking](#locking)).
- `src/atomic_dir.rs`: creates and deletes VM, base, and image directories whole, through a staging or trash directory.
- `src/name.rs`: validates VM, image, script, and action names.
- `src/base.rs`: builds the base (the Alpine minirootfs boot root and an Ubuntu image with OpenSSH and socat). It attaches an empty ext4 to a throwaway VM (`omvm __build`) and writes it as guest root, so ownership is correct on any host OS. It replaces `.base/` only on success, and `create` clones it.
- `src/disk.rs`: creates images, reads capacities, and swaps storage. Capacities are read from the images, not saved in the config.
- `src/ssh.rs`: SSH connections from the host. It uses only the generated `ssh_config` and relays to the VM's `ssh.sock` (guest vsock port 22) through `ProxyCommand` (`omvm __proxy`). A stopped VM is started without `init.sh` before relaying. The config directory is passed as an argument to `ProxyCommand` and the worker, so editors and other environments need no `OMVM_CONFIG_DIR`.
- `src/runtime.rs`: starts and stops workers. Stop is requested from the outer `omvm-init` through `ctl.sock`, not SSH. When saving an image of a running VM, it freezes `overlay.img` through `freeze.sock` before copying. A VM is considered running while its worker holds the `lease` lock. `src/lock.rs` has the per-VM lifecycle lock that prevents races between CLI operations.
- `src/vmm/`: the worker process that runs a VM (`omvm __worker`). `mod.rs` has the whole startup sequence, `libkrun.rs` is a safe wrapper over libkrun's C API, and `dl.rs` loads shared libraries. Host networking uses passt in `passt.rs` on Linux and libslirp in `slirp.rs` on macOS. `omvm-init` also starts the SSH agent relay (vsock → `/run/ssh-agent.sock`) and the start.d hooks during boot, so `start` finishes once SSH answers. `action/` receives host action requests from the guest (vsock → `action.sock`) and runs `actions/NAME` in the config directory; `action/protocol.rs` defines what the guest and the host send.
- `guest/`: guest start and stop. The worker serves these from memory as `/omvm-init` on the boot root on every start. Values such as disk labels, network settings, and vsock ports are defined in Rust, and the worker writes them as variables at the top of the script. `omvm-build` runs in the throwaway VM that builds the base. `omvm-action` is the guest command that calls host actions; for `--actions` VMs, the worker passes it to `omvm-init` in a variable.
- `src/guest_script.rs`: guest scripts, shell scripts sent over SSH. A new VM runs `init.sh` from the config directory once. `run` runs `scripts/NAME.sh`. `config/` holds examples. Only the selected script is sent, so updates also apply to existing VMs.
- `src/image.rs`: manages saved root systems (images).

### Reading order

1. `run` in `src/vmm/mod.rs`: everything passed to libkrun.
2. `src/vmm/libkrun.rs`: the libkrun function behind each setting.
3. `guest/omvm-init`: guest startup.
4. `start` in `src/runtime.rs`: launching the worker and waiting for SSH.

Locks, image saving (freeze), host actions, and rescue can wait.

## Locking

Changes to a VM are serialized by its lifecycle lock. While `init.sh` runs, that lock is released and the VM directory itself is locked, and a plain `stop` is refused. `stop -f` and `delete -f` can interrupt `init.sh`. `update` parses its arguments, takes the lock, checks that the VM is stopped, and applies the changes. Each disk is checked and converted on a working copy, one at a time, and replaces the original on success. When changing several disks, completed changes are kept if a later step fails. CPU, memory, port, and SSH agent settings are saved separately after the disk changes, so a failure there does not revert them. Changing only disks does not rewrite the config.

State shared between VMs (the base and images) is guarded by a single state directory lock. Disk preparation in `create`, and saving and deleting images, take it, so an image is not deleted while being copied.
