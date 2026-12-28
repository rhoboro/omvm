# Filesystems and host files

English | [日本語](ja/filesystem.md)

## Guest filesystems

| Guest path | Backing (on the host) | Type | Lifetime |
| --- | --- | --- | --- |
| `/` (lower layer) | `<VM>/base.img` | ext4 (label `omvm-base`, read-only) | Same as the VM |
| `/` (upper layer) | `upper/` and `work/` in `<VM>/overlay.img` | overlayfs on ext4 (label `omvm-ovl`) | Same as the VM |
| `/storage` | `<VM>/storage.img` | ext4 (label `omvm-data`) | Same as the VM |
| `/var/lib/docker`, `/var/lib/containerd` | `/storage/docker`, `/storage/containerd` | bind mount (set up by `run docker`) | Same as the VM |
| `/run`, `/tmp` | None | tmpfs | While running |

Boot sequence (`guest/omvm-init`):

1. libkrun boots with `<VM>/root/` (a boot root of BusyBox and musl from the Alpine minirootfs, virtiofs, read-only) as the root and runs `/omvm-init`, which the worker serves from memory with the VM's SSH keys in its variables. The variables also carry the host action client, names, and usage in `--actions` VMs, and the NICs and names in VMs on private networks.
2. It mounts the three disks while it configures the network ([network.md](network.md)): `base.img` read-only on `/run/omvm/lower`, `overlay.img` on `/run/omvm/disk`, and `storage.img`. It uses the `socat` inside `base.img` to start relaying SSH, then creates an overlayfs on `/run/omvm/root` with `/run/omvm/lower` as the lower layer and `/run/omvm/disk/upper` as the upper layer.
3. It mounts `/run` and `/tmp` of the overlay and writes the SSH host key, `authorized_keys`, and `sshd_config` to `/run/omvm`. In `--actions` VMs, it writes `omvm-action` and a copy per host action to `/run/omvm/bin` and the host action usage to `/run/omvm/usage`. None of this is written to the overlay. It moves the `storage.img` mount to `/storage`.
4. It makes the overlay the new root with `unshare -m` and `pivot_root`. In VMs with the SSH agent, private networks, names to remove from `/etc/hosts`, or `start.d` hooks, `/omvm-init services` updates `/etc/hosts` and starts the SSH agent relay before it starts `sshd`; other VMs start `sshd` directly. The outer `omvm-init` then starts relaying stop requests.
5. The `socat` from step 2 relays vsock port 22 to `sshd`. On the host, libkrun exposes it as `<VM>/ssh.sock`. The `start.d` hooks run once `sshd` listens.

`image create` on a running VM uses `<VM>/freeze.sock` (vsock). The `socat` that step 4 starts freezes `overlay.img` with the `fsfreeze` in `base.img`, and thaws it when the host sends a newline or closes the connection. `overlay.img` is also bind-mounted on `/mnt` in `base.img`. overlayfs does not follow mounts inside a layer, so the guest's root does not show it.

A stop request reaches the outer `omvm-init` through `<VM>/ctl.sock` (vsock), which runs `stop.d` once the `start.d` hooks have finished (waiting up to 1 second) and then shuts everything down. It uses only the boot root and the base, so a VM can be stopped even if the guest's sshd, socat, or shell is broken (`stop.d` does not run if the shell is broken).

With `start --rescue`, the upper layer of `/` is a throwaway tmpfs, and the VM's own root is mounted on `/rescue`. Boot continues even if `overlay.img` or `storage.img` cannot be mounted, but both image files must exist on the host.

The guest cannot write to `base.img`. The worker builds `omvm-init` from the running binary on every start, embedding values such as network settings (`src/vmm/mod.rs`), and never writes it to `<VM>/root/`.

To save disk space, the guest changes some apt defaults in `/etc/apt/apt.conf.d/90omvm`: package lists are stored compressed, the cache is built in memory, downloaded `.deb` files are not kept, and connections time out. Edit that file in the VM, or override it with a later file such as `99local`.

`/etc/dpkg/dpkg.cfg.d/90omvm` sets `force-unsafe-io`, so dpkg does not sync each file it unpacks. Instead, apt runs `sync` after each dpkg run (`DPkg::Post-Invoke` in the apt file above). If the host crashes or the worker is killed during an installation, or shortly after a direct `dpkg -i`, packages may be left broken.

### Capacity and where to put files

| Option | Sizes | In images and clones |
| --- | --- | --- |
| `--overlay` | `overlay.img`, the amount writable to `/` | Included |
| `--disk` | `storage.img` (`/storage`) | Not included |

The lower layer uses no capacity. Both disks are sparse files, so the host spends only what has been written. They are mounted with `discard`, so space freed in the guest returns to the host. When `overlay.img` is full, nothing, including apt and git, can write anywhere under `/`.

Choose where to put large build outputs, such as Rust's `target/`, as follows.

- `target/` in the repository (default): included in images, so VMs created from them start already built. Grow `--overlay` as needed.
- `/storage/target`: keeps images small, and a growing `target/` does not affect `/`. Every new VM does a full build, and the capacity is shared with Docker.

To use `/storage`, set it in `~/.cargo/config.toml`. This also applies to processes that do not read shell rc files, such as Zed's rust-analyzer.

```toml
[build]
target-dir = "/storage/target"
```

## Images

### What is saved

`omvm image create` copies these four items (`base::copy` and `vm::copy_overlay`).

| Item | Contents |
| --- | --- |
| `root/` | Boot root |
| `base.img` | Root of Ubuntu Base plus OpenSSH and socat (the overlay's lower layer) |
| `overlay.img` | Every change to the root: apt packages, `/etc`, and everything under `/home/ubuntu` (`~/apps`, `mise` tools, shell history, tool credentials, and so on) |
| `provisioned` | Marker that `init.sh` has run. If present, `start` skips `init.sh` |

### What is not saved

| Item | Reason |
| --- | --- |
| `storage.img` (`/storage`: Docker images, containers, and volumes) | Not copied. A new VM gets an empty disk. Docker itself is in the overlay and is saved |
| `config` (CPU, memory, ports, host action timeout, and whether NAT, the SSH agent, host actions, and nested virtualization are used) and networks | Set by `create` and `update` arguments |
| The other files in the VM directory, such as keys, sockets, and logs (see [Host files](#host-files)) | Generated per VM or while it runs |
| `/run`, `/tmp` | tmpfs |

### How it works

- Copy: `disk::clone` uses `clonefile(2)` on macOS, which clones a directory tree in one call, and `cp -a --reflink=auto --sparse=always` on Linux and other filesystems. On filesystems that support cloning, blocks are shared, so even a 10 GiB `overlay.img` copies quickly without using more space. Otherwise it is an ordinary copy. `base.img` is never written after it is built, so `base::copy` hard-links it instead, and VMs and images share its blocks and the host's page cache.
- Publish: the image is built in `.images/.staging-<PID>/` and `rename`d to `.images/<name>`. It fails if an image with that name exists.
- Locking: an `flock` on `.locks/.state` serializes saving, deletion, and disk preparation in `create`. The source VM's lifecycle lock (`.locks/<VM name>`) is taken.
- Saving a running VM: `lifecycle::while_frozen` copies while the guest's `overlay.img` is frozen. Freezing flushes dirty pages, so the image is consistent, with an empty journal, and includes unsynced data. Writes to `/` wait while frozen, but cloning finishes quickly. If `omvm` fails or is killed midway, the connection closes and the filesystem thaws. A VM cannot be saved while `init.sh` is running.
- `create --image`: the same four items are copied into the new VM directory, and `storage.img` and `guest-config/` are created fresh. With `--overlay`, `overlay.img` is resized after the copy. Even from an old image, `omvm-init` is replaced at startup with the one in the current binary.

## Host files

### `OMVM_HOME` (default `~/.local/share/omvm`)

All files that `omvm` creates are here. The location is based on `$HOME` on every OS; `XDG_DATA_HOME` and macOS's `~/Library` are not used.

```text
$OMVM_HOME/
├── .base/{root/,base.img,versions,format} # Base, cloned for each VM
├── .bin/<dev>-<inode>-<mtime>/omvm        # omvm that workers run (hard link or copy); start and delete remove those no worker runs
├── .templates/<disk>-<GiB>g-<version>.img # Empty overlay.img and storage.img of the default size, cloned for each VM
├── .staging-<PID>/  .trash-<PID>/         # Left by interrupted create, init, or delete; removed by the next create or init
├── .previous-.base/                       # Left by an interrupted init; restored or removed by the next command that needs the base
├── networks.conf                          # Private networks: subnets, VMs and their addresses, addresses held for reuse, generation
├── .locks/
│   ├── .state                            # Lock for the whole state directory
│   └── <VM name>                         # Per-VM lock; remains after omvm delete
├── .images/
│   ├── .staging-<PID>/  .trash-<PID>/     # Left by interrupted save or deletion; removed by the next save
│   └── <image name>/{root/,base.img,overlay.img,provisioned,format}
└── <VM name>/
    ├── config                             # Settings from create and update
    ├── root/                              # Boot root
    ├── base.img                           # Guest root (lower layer, read-only)
    ├── overlay.img  storage.img           # Sparse files
    ├── overlay.resize  storage.resize     # Left by an interrupted update
    ├── provisioned                        # Marker that init.sh has run
    ├── id_ed25519                         # Client key omvm logs in with
    ├── guest-config/                      # key.pub, ssh_host_ed25519_key(.pub)
    ├── known_hosts                        # VM host key (also read by external SSH clients)
    ├── ssh_config                         # Host settings used by omvm and external SSH clients
    ├── ssh.sock                           # Unix socket to the guest's sshd (vsock)
    ├── ctl.sock                           # Unix socket for stop requests (vsock)
    ├── freeze.sock                        # Unix socket for image create to freeze overlay.img (vsock)
    ├── agent.sock                         # --ssh-agent only; Unix socket for SSH agent requests from the guest (vsock)
    ├── action.sock                        # --actions only; Unix socket for host action requests from the guest (vsock)
    ├── actctl.sock                        # --actions only; Unix socket the CLI uses to list and cancel running host actions
    ├── net.sock                           # Unix socket for frames from the workers of VMs on the same networks
    ├── nat.sock                           # Legacy path; stale sockets are cleaned up, new NAT does not create it
    ├── hosts-generation                   # Generation of the private networks whose names the guest got last
    ├── rescue                             # Present if the last start used --rescue
    ├── nat.lease                          # Held until the NAT child closes its sockets
    └── lease  console.log                 # The worker holds lease and records its PID and omvm version there
```

Each VM's `ssh_config` contains the paths of `OMVM_HOME`, the `omvm` binary as invoked (a link such as Homebrew's is kept, not resolved), and the config directory, so these paths must be UTF-8 without newlines, `"`, `\`, `$`, `%`, or `` ` ``. Because macOS limits the length of Unix socket paths, `<state directory>/<VM name>/freeze.sock` must be at most 103 bytes. A VM name can be at most 63 characters, and at most "90 minus the byte length of the state directory's real path" characters. For example, `/Users/alice/.local/share/omvm` (30 bytes) allows up to 60 characters.

The E2E tests use `/tmp/omvm-e2e.XXXXXXXX` and delete it on exit. It remains if a test VM could not be deleted.

### Outside `OMVM_HOME`

| Location | Created by | Contents |
| --- | --- | --- |
| `${CARGO_HOME:-~/.cargo}/bin/omvm`, `.crates.toml`, `.crates2.json` | `cargo install` | Binary and install records. Removed by `cargo uninstall omvm` |
| `target/` in the repository | `cargo build` | Build outputs |
| `Include` line in `~/.ssh/config` | You | Loads each VM's `ssh_config`, for external SSH clients and Zed |
| Shell configuration files | You | `OMVM_HOME`, `PATH`, and so on |
| Zed connection history and settings | Zed | Connections opened with `ssh://<VM name>.omvm/...` from `omvm url`. Settings are in `~/.config/zed/`; history is in `~/Library/Application Support/Zed/` on macOS and `~/.local/share/zed/` on Linux |
| macOS: Homebrew packages (`/opt/homebrew`) | You | omvm from `brew install rhoboro/tap/omvm`, libkrun, libkrunfw, e2fsprogs. May be shared with other software |
| Linux: distribution packages or `make install` | You | libkrun, libkrunfw, e2fsprogs. libkrun built from source installs to `/usr/local` by default |

`omvm` does not create: `~/.ssh/known_hosts` (it sets `UserKnownHostsFile` to a per-VM file), launchd or systemd services, keychain items, or files in `~/.config`.

### Running processes

A VM runs as an `omvm __worker <VM directory> <fd> <config directory>` process, detached with `setsid`. With NAT enabled, an `omvm __nat` child process relays guest traffic; it receives the worker's connected Unix datagram socket and lease file descriptors. Each running host action has an `omvm __action_monitor` helper process. A VM is considered running while the worker holds the `flock` on `<VM name>/lease`.
