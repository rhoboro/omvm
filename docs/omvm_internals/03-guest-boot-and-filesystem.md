# Chapter 3: Guest Bootstrap and the Layered Filesystem — `guest/omvm-init`

English | [日本語](../ja/omvm_internals/03-guest-boot-and-filesystem.md)

In the previous chapter, the worker configured `libkrun` and entered the guest kernel. This chapter traces `guest/omvm-init`, the first user-space script executed inside the virtual machine.

A standard Linux distribution boots by unpacking an initramfs, starting `systemd` and `udev`, and resolving a graph of service units—a process that takes several seconds. `omvm` bypasses `systemd` entirely. In a single POSIX shell script, `guest/omvm-init` mounts the disks in parallel, constructs the root OverlayFS, configures networking, launches `sshd`, and handles clean shutdown in tens of milliseconds.

## 3.1 Background: OverlayFS, Mount Namespaces, and `pivot_root`

Three Linux kernel filesystem mechanisms underpin the guest environment:

### 1. OverlayFS

OverlayFS unions multiple directories into a single unified hierarchy:

- Lower layer (`lowerdir`): A read-only directory tree. In `omvm`, this is `/run/omvm/lower`, where the read-only `base.img` (Ubuntu Base plus OpenSSH and `socat`) is mounted.
- Upper layer (`upperdir`): A writable directory tree. In `omvm`, this is `/run/omvm/disk/upper` on the VM's `overlay.img`.
- Work directory (`workdir`): An empty scratch directory on the same filesystem as `upperdir` (`/run/omvm/disk/work`) used by OverlayFS to prepare atomic changes.
- Merged view: The mountpoint (`/run/omvm/root`) where the combined filesystem appears.

When a guest process reads an unmodified file (such as `/etc/passwd`), it reads directly from the lower layer (`base.img`). The first time a process opens a lower-layer file for writing, the kernel copies the file into `upperdir` (a "copy-up") and modifies the upper copy. Deleting a file creates a "whiteout" marker in `upperdir` that hides the lower file.

Because `base.img` is never modified, every VM on the host can share the exact same `base.img` inode while keeping all per-VM changes isolated in `overlay.img`.

### 2. Mount Namespaces and Propagation

Every Linux process belongs to a mount namespace that defines the set of mounted filesystems it sees. Running `unshare -m` creates a new mount namespace initialized with a copy of the current mount table.

However, Linux mounts also have a propagation type (`shared`, `private`, `slave`, `unbindable`). If the root mount is `shared`, mounts and unmounts performed inside the new namespace propagate back to the parent namespace. Running `mount --make-rprivate /` at the start of boot marks the entire mount tree as recursively `private`, ensuring that mounts inside the workload namespace never leak out.

### 3. Why `pivot_root` Instead of `chroot`?

Once the merged OverlayFS is mounted at `/run/omvm/root`, how should the guest switch `/` to it? While `chroot` is well known, `omvm-init` uses `pivot_root` inside a new mount namespace instead:

- `chroot` only changes the root directory attribute of the calling process; it leaves the initial `virtio-fs` boot root at the top of the kernel's mount tree. If a user runs Docker inside the VM and executes `docker exec`—which enters a container's mount namespace via `/proc/<pid>/ns/mnt`—processes can end up seeing the underlying `virtio-fs` root instead of the Ubuntu OverlayFS.
- `pivot_root new_root put_old` swaps the actual root of the current mount namespace to `new_root` and moves the old root to `put_old` (for example, `/mnt`), which can then be detached immediately with `umount -l /mnt` (a lazy unmount). The OverlayFS becomes the true root of the mount tree.

## 3.2 Two-Stage Root Architecture and Process Hierarchy

The diagram below illustrates how processes and mount namespaces are separated inside the guest:

```mermaid
graph TD
    subgraph BootNS["Boot Mount Namespace (/ is virtio-fs <VM>/root)"]
        PID1["PID 1: libkrun built-in init"]
        OuterInit["Outer /omvm-init<br/>(disk mounts, stop listener, cleanup)"]
        Relays["socat relays (chroot /run/omvm/lower)<br/>- vsock:22 -> 127.0.0.1:22 (SSH)<br/>- vsock:6002 -> kill -USR1 (stop)<br/>- vsock:6003 -> fsfreeze /mnt (freeze)"]
    end

    subgraph WorkloadNS["Workload Mount Namespace (after unshare -m + pivot_root, / is OverlayFS)"]
        Sshd["/usr/sbin/sshd (main workload process)"]
        AgentRelay["socat (/run/ssh-agent.sock -> vsock:2:6001)"]
        StartHooks["/etc/omvm/start.d/* (dockerd, etc.)"]
    end

    PID1 --> OuterInit
    OuterInit --> Relays
    OuterInit -->|unshare -m & pivot_root| Sshd
    Sshd -.->|via services when needed| AgentRelay
    Sshd -.->|via services when needed| StartHooks
```

A crucial design property here is that the outer `/omvm-init` and the control/freeze `socat` relays remain in the boot mount namespace, running exclusively off the read-only boot root (`<VM>/root/`) and the read-only base (`base.img`). Even if a user or AI agent corrupts `/usr`, `/bin/sh`, or `sshd` in the Ubuntu overlay, the host can still freeze the disk (`freeze.sock`) and cleanly shut down the VM (`ctl.sock`).

## 3.3 Early Boot: Overlapping Disk Mounts and Network Setup

Let us trace `guest/omvm-init` from where execution begins, after the function definitions:

```sh
# guest/omvm-init
# No bootstrap writes to the host's shared boot tree, even for scratch dirs.
echo 'omvm-init: mounting the root overlay' >&2
mount --make-rprivate /
mount -t tmpfs -o mode=0755 tmpfs /run
mkdir -p "$root" "$lower" "$disk" "$scratch" "$stage/storage"
trap cleanup EXIT
# Overlap all three disk mounts and network/device setup.
mount -t ext4 -o ro "LABEL=$BASE_LABEL" "$lower" &
base=$!
mount -t ext4 -o discard "LABEL=$STORAGE_LABEL" "$stage/storage" &
storage=$!
```

1. Lines prefixed with `omvm-init: ` on stderr are picked up by `lifecycle::start` on the host from `console.log` and echoed to the user's terminal while waiting for SSH.
2. Mounting a `tmpfs` at `/run` gives the bootstrap script a writable staging area (`STAGE=/run/omvm`) without ever writing to the shared `<VM>/root/` directory on the host.
3. The mounts of `base.img` (`omvm-base`), `storage.img` (`omvm-data`), and `overlay.img` (`omvm-ovl`), along with `/dev` and network interface configuration, are launched concurrently as background jobs (`&`). Notice that the writable ext4 disks are mounted with `-o discard`: when files are deleted in the guest, the kernel issues TRIM commands through `virtio-blk`, punching holes in the host's sparse `.img` files and returning disk space to the host.

Meanwhile, the device and network job configures `/dev` and the NICs:

```sh
# guest/omvm-init
{
    ln -s /proc/self/fd/0 /dev/stdin
    ln -s /proc/self/fd/1 /dev/stdout
    ln -s /proc/self/fd/2 /dev/stderr
    chmod 666 /dev/fuse /dev/net/tun
    mount -o remount,gid=5,mode=620 /dev/pts
    ip link set lo up
    if [ -n "${ADDRESS:-}" ]; then
        ip link set dev eth0 mtu "$MTU" up
        ip addr add "$ADDRESS" dev eth0
        ip route add default via "$GATEWAY"
    fi
    # Private networks: a NIC per network, known by its MAC, with only its own subnet's route.
    if [ -n "${NET_IFACES:-}" ]; then
        printf '%s' "$NET_IFACES" | while read -r mac address; do
            for dev in /sys/class/net/*; do
                IFS= read -r cur_mac < "$dev/address" || continue
                [ "$cur_mac" = "$mac" ] || continue
                ip link set dev "${dev##*/}" mtu "$MTU" up
                ip addr add "$address" dev "${dev##*/}"
            done
        done
    fi
} &
devices=$!
```

Because `udev` is not running, `/omvm-init` sets up standard `/dev/std*` links, permissions on `/dev/fuse` and `/dev/net/tun`, and `/dev/pts` options (`gid=5` is Ubuntu's `tty` group).

For networking, `omvm-init` avoids DHCP entirely. Because the worker embedded `$ADDRESS` (`10.0.2.15/24`) and `$GATEWAY` (`10.0.2.2`) directly into the script, `ip addr add` and `ip route add` configure `eth0` in a few milliseconds without waiting for a DHCP round trip. For private networks (`NET_IFACES`), it matches each interface by reading `/sys/class/net/*/address` with the shell's built-in `read` and configures its MTU (`65520`) and subnet address.

## 3.4 Starting the SSH Relay and Mounting the Overlay

As soon as `overlay.img` and `base.img` finish mounting, `omvm-init` starts the SSH `socat` relay and mounts the OverlayFS:

```sh
# guest/omvm-init
overlay=1
if ! mount -t ext4 -o discard "LABEL=$OVERLAY_LABEL" "$disk"; then
    [ -n "${RESCUE:-}" ]
    overlay=
fi
wait "$base"
relay -b 262144 "VSOCK-LISTEN:$SSH_PORT,fork,backlog=128" \
    TCP4:127.0.0.1:22,nodelay,forever,interval=0.001

if [ -n "${RESCUE:-}" ]; then
    echo 'omvm-init: rescue mode: changes to / are discarded; the VM system is at /rescue' >&2
    mount -t tmpfs -o mode=0755 tmpfs "$scratch"
    mount_root "$scratch" "$root"
    mkdir "$root/rescue"
    if [ -n "$overlay" ]; then mount_root "$disk" "$root/rescue"; fi
    layer=$scratch
else
    mount_root "$disk" "$root"
    layer=$disk
fi
```

The `relay` helper runs `chroot "$lower" /usr/bin/socat "$@" </dev/null &`. Every flag passed to `socat` reflects a specific performance or reliability requirement:

- `-b 262144`: Raises `socat`'s transfer buffer from the default 8 KiB to 256 KiB, tripling guest-to-host transfer speeds during `omvm cp`.
- `backlog=128`: Raises the listen queue from `socat`'s default of 5 so bursts of concurrent SSH connections are not reset.
- `nodelay`: Sets `TCP_NODELAY` on the loopback connection to `sshd`, preventing Nagle's algorithm from adding latency to the SSH handshake.
- `forever,interval=0.001`: Even though `sshd` has not started yet, `socat` begins listening on vsock port 22 immediately. When the host's readiness probe connects, `socat` accepts the connection and retries `127.0.0.1:22` every 1 millisecond (`interval=0.001`) until `sshd` binds its socket.

In normal mode, `mount_root` mounts the OverlayFS at `$root` (`/run/omvm/root`) with `$disk/upper` (`overlay.img`) as the upper layer, and recursively bind-mounts `/dev`, `/proc`, and `/sys`. In rescue mode (`omvm start NAME --rescue`), it uses a throwaway `tmpfs` (`$scratch`) as the upper layer of `/` and mounts the VM's real system at `/rescue`, allowing a user to SSH in and repair a broken `overlay.img`.

## 3.5 Pre-Pivot Staging with BusyBox and `/etc/resolv.conf` Ownership

Before pivoting into Ubuntu, `omvm-init` prepares `/run`, `/tmp`, SSH keys, host action binaries, and `sshd_config` using BusyBox and shell built-ins. Doing this before `pivot_root` avoids executing Ubuntu 26.04's 10 MB `uutils` `coreutils` binary on the critical boot path (which costs ~3 ms on first exec).

Consider how `/etc/resolv.conf` is managed:

```sh
# guest/omvm-init
resolv_conf=$root/etc/resolv.conf
record=$layer/resolv.conf
resolv=
{ IFS= read -r line && ! { IFS= read -r rest || [ -n "$rest" ]; } && resolv=$line; } 2>/dev/null <"$resolv_conf" || :
written=
if [ -e "$record" ]; then
    IFS= read -r written <"$record" || :
elif [ -n "${DNS:-}" ] && [ "$resolv" = "nameserver $DNS" ] && [ ! -L "$resolv_conf" ]; then
    written=$resolv
fi
recorded=$written
if [ -n "${ADDRESS:-}" ]; then
    if [ -L "$resolv_conf" ]; then
        # An absolute link leads to its target only in the guest's root. systemd-resolved's
        # leads into /run, which starts empty.
        # shellcheck disable=SC2016 # Expanded by the guest's shell.
        chroot "$root" /bin/sh -c 'file=$(readlink -m /etc/resolv.conf)
            mkdir -p "$(dirname "$file")" && printf "nameserver %s\n" "$1" >"$file"' omvm-init "$DNS"
    elif [ "$resolv" != "nameserver $DNS" ]; then
        printf 'nameserver %s\n' "$DNS" >"$resolv_conf"
        written="nameserver $DNS"
    fi
elif [ -n "$resolv" ] && [ "$resolv" = "$written" ] && [ ! -L "$resolv_conf" ]; then
    busybox rm "$resolv_conf"
    written=
fi
if [ ! -e "$record" ] || [ "$written" != "$recorded" ]; then
    printf '%s\n' "$written" >"$record"
fi
```

Why is this logic more involved than `printf 'nameserver %s\n' "$DNS" > "$resolv_conf"`?

1. Avoiding unnecessary copy-up: If `/etc/resolv.conf` already contains `nameserver 10.0.2.2`, skipping the write avoids dirtying or copying up the file in the overlay.
2. Following absolute symlinks inside the guest root: If a user or package inside the guest replaced `/etc/resolv.conf` with an absolute symlink (e.g., `/etc/resolv.conf -> /run/systemd/resolve/stub-resolv.conf`), redirecting to `$root/etc/resolv.conf` from the outer boot root would resolve the target relative to the read-only boot root and fail. When `[ -L "$resolv_conf" ]` is true, `omvm-init` writes through `chroot "$root"` so the symlink resolves inside the guest's tree.
3. Respecting user edits when NAT is disabled: If a VM is later updated with `--no-nat`, leaving `omvm`'s `nameserver 10.0.2.2` line in place would cause DNS lookups in the guest to hang waiting for a non-existent gateway. However, if the user customized `/etc/resolv.conf`, `omvm` must not delete their file. Therefore, `omvm` records the exact line it wrote in `$layer/resolv.conf` (outside the overlay view) and removes `/etc/resolv.conf` on a `--no-nat` boot only if it is still a regular file matching that recorded line.

Next, `omvm-init` writes the SSH keys, host action wrappers, and `sshd_config` into `/run/omvm` (which resides on `tmpfs`):

```sh
# guest/omvm-init
umask 022
printf '%s\n' "$AUTHORIZED_KEY" > "$stage_root/authorized_keys"
(umask 077 && printf '%s\n' "$HOST_KEY" > "$stage_root/ssh_host_ed25519_key")
session_env=LANG=C.UTF-8
if [ -n "${ACTION_CLIENT:-}" ]; then
    mkdir "$stage_root/bin"
    for name in omvm-action $ACTION_NAMES; do
        printf '%s\n' "$ACTION_CLIENT" > "$stage_root/bin/$name"
    done
    chmod 755 "$stage_root/bin"/*
    printf '%s' "$ACTION_USAGE" > "$stage_root/usage"
    session_env="$session_env PATH=$PATH:$stage/bin"
fi
if [ -n "${AGENT_PORT:-}" ]; then
    session_env="$session_env SSH_AUTH_SOCK=/run/ssh-agent.sock"
fi
```

Because these files live on `/run/omvm` (`tmpfs`), neither the VM's SSH keys nor its host action scripts are ever written to `overlay.img`. When `omvm image create` snapshots `overlay.img`, the resulting image stays clean of per-VM secrets and runtime state.

## 3.6 `pivot_root`, Service Startup, and Stop/Freeze Relays

Once `storage.img` is moved into `$root/storage` and device setup completes, `omvm-init` spawns the workload namespace:

```sh
# guest/omvm-init
if [ -n "${AGENT_PORT:-}" ] || hosts_pending "$root" || has_hooks "$root/etc/omvm/start.d"; then
    # shellcheck disable=SC2016 # Expanded by the new shell.
    unshare -m sh -c 'cd "$1" && pivot_root . mnt && umount -l /mnt && exec sh /proc/self/fd/8 services' \
        omvm-init "$root" 8</omvm-init &
else
    echo 'omvm-init: starting sshd' >&2
    # shellcheck disable=SC2016 # Expanded by the new shell.
    unshare -m sh -c 'cd "$1" && pivot_root . mnt && umount -l /mnt && exec /usr/sbin/sshd -D -e -f "$2"' \
        omvm-init "$root" "$stage/sshd_config" &
fi
workload=$!
```

Notice the two branches:

- For a minimal VM (no `--ssh-agent`, no private networks or stale `/etc/hosts` block, and no `/etc/omvm/start.d` hooks), `unshare -m` pivots the root, lazily unmounts the old root at `/mnt`, and `exec`s `/usr/sbin/sshd` directly without spawning an intermediate shell.
- When any of those features are active, the outer shell opens `/omvm-init` on file descriptor 8 (`8</omvm-init`) before pivoting, and runs `exec sh /proc/self/fd/8 services` inside the new root (where `/omvm-init` no longer exists on the filesystem after `/mnt` is unmounted).

Inside the `services` block, `/etc/hosts` is updated, the `socat` relay for `/run/ssh-agent.sock` is started, and `/etc/omvm/start.d/*` hooks are queued in the background before `exec /usr/sbin/sshd`:

```sh
# guest/omvm-init (inside services)
    if has_hooks /etc/omvm/start.d; then
        (
            exec 9>"$stage/setup.lock" </dev/null
            flock 9
            until [ -e /run/sshd.pid ]; do sleep 0.01; done
            cd /root
            for hook in /etc/omvm/start.d/*; do
                [ -x "$hook" ] || continue
                "$hook" 9>&- || echo "$hook failed" >&2
            done
        ) 2>&1 | progress &
    fi
```

Waiting for `/run/sshd.pid` (`until [ -e /run/sshd.pid ]; do sleep 0.01; done`) ensures that heavy startup hooks like `dockerd` do not compete with `sshd` for the guest's vCPU while `omvm start` is waiting for SSH to answer. Holding `$stage/setup.lock` (FD 9, closed across `"$hook" 9>&-` so daemons do not inherit it) also serializes `start.d` hooks against concurrent `omvm run` scripts and `stop.d` hooks.

Finally, after spawning `workload`, the outer `/omvm-init` starts the stop and freeze relays and waits:

```sh
# guest/omvm-init
trap stop USR1
relay "VSOCK-LISTEN:$CONTROL_PORT,fork" "SYSTEM:kill -USR1 $$ && echo ok"
if [ -n "$overlay" ]; then
    mount -o bind "$disk" "$lower/mnt"
    relay "VSOCK-LISTEN:$FREEZE_PORT,fork" "SYSTEM:trap true PIPE; fsfreeze -f /mnt || exit; \
echo frozen; read -r _; fsfreeze -u /mnt && echo thawed"
fi
wait "$workload"
```

## 3.7 Clean Shutdown via Mount Namespace Identification

When the host runs `omvm stop`, it connects to `<VM>/ctl.sock` (`CONTROL_PORT` = 6002). The relay sends `SIGUSR1` to the outer `/omvm-init` (`$$`) and replies `ok`. The `stop` handler runs `/etc/omvm/stop.d/*` (via `nsenter -t "$workload" -m`) and calls `exit 0`, triggering the `EXIT` trap `cleanup`:

```sh
# guest/omvm-init
workload_pids() {
    # Shell tests only: forking per process makes each scan slow during shutdown.
    pids=
    for proc in /proc/[0-9]*; do
        # Kernel threads such as kdevtmpfs have no executable and never exit.
        [ -e "$proc/exe" ] || continue
        [ "${proc##*/}" = 1 ] || [ "$proc/ns/mnt" -ef "/proc/$$/ns/mnt" ] || pids="$pids ${proc##*/}"
    done
}
```

How does `workload_pids` identify every process that needs to be terminated without killing PID 1 or the outer `/omvm-init` itself?

1. It uses pure shell globbing (`/proc/[0-9]*`) and built-in `[` tests rather than forking `ps` or subshells.
2. `[ -e "$proc/exe" ]` skips kernel threads (whose `/proc/<pid>/exe` symlink has no target).
3. `[ "$proc/ns/mnt" -ef "/proc/$$/ns/mnt" ]` checks whether the process shares the same mount namespace inode as the outer `/omvm-init` (`$$`).

Because `sshd`, user login sessions, background services, and Docker containers all live in the `unshare -m` mount namespace (or child namespaces created from it), any user-space process whose mount namespace differs from `/proc/$$/ns/mnt` is part of the workload. `cleanup` sends `SIGTERM` to those PIDs, waits briefly with exponential backoff (`wait_gone`), sends `SIGKILL` to any stragglers, kills the `socat` relays (`relay_pids`), and finally unmounts all `/run/omvm/*` mounts in reverse order in a single `umount` invocation. Because a clean `umount` flushes ext4 metadata and data to disk, `sync` is only needed as a fallback if an unmount fails.
