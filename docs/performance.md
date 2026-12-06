# Performance

English | [日本語](ja/performance.md)

This page records how omvm was made fast: what was adopted, its trade-offs, and what was tried and dropped. Unless noted, figures were measured on an Apple M5 with macOS and libkrun 1.19.8.

## Approach

- Stock libkrun, libkrunfw, and the host's OpenSSH are used as they are. Changes that need a patched libkrun or kernel are not adopted, even when they are large.
- Work that is the same for every VM is done once, when the base is built.
- A change is adopted only if it is consistently faster, beyond the variance. It is not adopted if it makes behavior fragile under load.
- Guest steps are timed with `echo M1 >/dev/kmsg` markers in `guest/omvm-init`, read with `sudo dmesg` over SSH. Host-side steps are timed by when lines arrive in `console.log`.
- The figures are measured as in [Benchmarks](development.md#benchmarks), on VMs with 1 vCPU and 1 GiB. The first group of rows is for a VM with Docker, set up as in [usage](usage.md), the second for a minimal VM without Docker.
- Keep `main` up to date. When releasing, rename `main` to the release and add a new `main` above it. Release sections are not updated afterwards.

## main

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 39 | 33 | 58 |
| `omvm ssh` | 43 | 37 | 78 |
| `ssh NAME.omvm` to a stopped VM (starts it) | 190 | 179 | 208 |
| `omvm run` | 42 | 35 | 83 |
| `ssh NAME.omvm omvm-action id` (a host action) | 55 | 51 | 268 |
| `omvm cp` 256 MiB host to VM | 692 | 624 | 833 |
| `omvm cp` 256 MiB VM to host | 376 | 366 | 398 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` after use | 140 | 78 | 148 |
| `omvm stop` 1 s after `omvm start` | 74 | 52 | 140 |
| `omvm start` | 136 | 132 | 184 |
| `omvm create --image` | 167 | 161 | 257 |
| `omvm delete -f` | 43 | 30 | 47 |
| `omvm image create` | 84 | 56 | 107 |
| `omvm create --no-image` | 165 | 156 | 189 |
| `omvm stop` (minimal) | 29 | 26 | 29 |
| `omvm start` (minimal) | 127 | 123 | 142 |
| `omvm image delete` | 27 | 26 | 51 |

## v0.4.0

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 39 | 33 | 58 |
| `omvm ssh` | 43 | 37 | 78 |
| `ssh NAME.omvm` to a stopped VM (starts it) | 190 | 179 | 208 |
| `omvm run` | 42 | 35 | 83 |
| `ssh NAME.omvm omvm-action id` (a host action) | 55 | 51 | 268 |
| `omvm cp` 256 MiB host to VM | 692 | 624 | 833 |
| `omvm cp` 256 MiB VM to host | 376 | 366 | 398 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` after use | 140 | 78 | 148 |
| `omvm stop` 1 s after `omvm start` | 74 | 52 | 140 |
| `omvm start` | 136 | 132 | 184 |
| `omvm create --image` | 167 | 161 | 257 |
| `omvm delete -f` | 43 | 30 | 47 |
| `omvm image create` | 84 | 56 | 107 |
| `omvm create --no-image` | 165 | 156 | 189 |
| `omvm stop` (minimal) | 29 | 26 | 29 |
| `omvm start` (minimal) | 127 | 123 | 142 |
| `omvm image delete` | 27 | 26 | 51 |

### Measures

| Area | Measure | Effect | Trade-off |
| --- | --- | --- | --- |
| Start | Keep the VM directory's `omvm` when it already links to the same file. macOS can take about 20 ms on the first exec through a new link | `start` 139 ms to 124 ms. `ssh NAME.omvm` to a stopped VM 200 ms to 177 ms | None |
| Private networks | Give their NICs the receive buffers for TSO and the same MTU as `eth0` (65520) instead of 1500 | TCP between two VMs with 2 vCPUs went from about 4.2 Gbit/s to 37 Gbit/s (iperf3). Latency and small packets unchanged | None |
| Data transfer | Replace libslirp (macOS) and passt (Linux) with gvproxy in vfkit mode, which exchanges frames with libkrun as Unix datagrams. gvproxy's QEMU mode over a Unix stream was slower into the guest: about 650 to 720 MB/s on macOS | 2 GiB over TCP with 2 vCPUs. macOS: guest to host 1,134 to 2,204 MB/s, host to guest 1,139 to 1,816 MB/s, through `-p` host to guest 1,128 to 1,865 MB/s and guest to host 1,382 to 3,718 MB/s. Linux in nested KVM: 717 to 1,112, 276 to 753, 291 to 787, and 619 to 1,056 MB/s | One gvproxy process per VM, about 25 to 47 MB resident. `start` about 15 ms slower on macOS |
| SSH | Relay in `omvm __proxy` itself instead of exec'ing the VM directory's `omvm-ssh-proxy` | One exec fewer per connection. `ssh NAME.omvm` 40 ms to 38 ms, `omvm ssh` 46 ms to 42 ms, `omvm run` 43 ms to 40 ms | macOS Activity Monitor no longer tells the SSH relay from the VM by executable name |

## v0.3.0

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 39 | 34 | 46 |
| `omvm ssh` | 45 | 40 | 49 |
| `ssh NAME.omvm` to a stopped VM (starts it) | 174 | 170 | 180 |
| `omvm run` | 41 | 36 | 45 |
| `ssh NAME.omvm omvm-action id` (a host action) | 53 | 52 | 259 |
| `omvm cp` 256 MiB host to VM | 696 | 626 | 740 |
| `omvm cp` 256 MiB VM to host | 369 | 363 | 446 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` | 89 | 59 | 147 |
| `omvm start` | 123 | 122 | 124 |
| `omvm create --image` | 152 | 150 | 177 |
| `omvm delete -f` | 38 | 32 | 63 |
| `omvm image create` | 86 | 63 | 109 |
| `omvm create --no-image` | 135 | 131 | 154 |
| `omvm stop` (minimal) | 27 | 16 | 29 |
| `omvm start` (minimal) | 114 | 113 | 116 |
| `omvm image delete` | 27 | 27 | 47 |

### Measures

| Area | Measure | Effect | Trade-off |
| --- | --- | --- | --- |
| Create | Clone the boot root directory with one `clonefile(2)` instead of `cp -c` per file | 60 ms to 4 ms | Falls back to `cp` on non-APFS volumes. On Linux without reflink, `cp` copies about 220 MiB per VM |
| Create | In `omvm create --image --overlay`, resize the cloned overlay before publishing the VM instead of cloning it again | One copy fewer | None |
| Boot | Pass `cryptomgr.notests=1` to the kernel, as Kata Containers does | About 40 ms | Broken crypto implementations are not detected at boot |
| Boot | Serve `/omvm-init` from memory (`krun_fs_add_overlay_file`) with the SSH keys in its variables | One virtio-fs device and its mount fewer | The script holds the host key; it is readable only by root in the boot namespace |
| Boot | Pass the host action client, names, and usage in the same variables, and write them with shell builtins instead of a mount, `install`, and an `ln` per name | The `--actions` setup went from 5.2 ms to 1.3 ms | Each host action is a 3 KiB copy of the client instead of a link |
| Boot | Run the `start.d` hooks once `sshd` writes its PID file | `start` of a VM with Docker went from 124 ms to 115 ms; the hooks no longer compete with `sshd` for the CPU | Docker starts a few ms later. A stop right after start waits for the hooks (up to 1 s) and takes 30 to 90 ms |
| Boot | Mount the base and overlay disks at the same time, and the storage disk during the network setup | A few ms each | None |
| Boot | Configure the network with one `ip -batch` | A few ms | None |
| Stop | Unmount the bootstrap's mounts with one `umount` instead of one per mount | About 8 ms; `stop` of a VM with Docker went from 39 ms to 29 ms | None |
| Host actions | Return the exit status on a second connection, and have the guest client read and write with blocking calls (socat's `nofork`) instead of relaying through socat and perl | No hang when the host closes before the guest reads the output: libkrun resets the connection with zero credit, and Linux then never reports the socket writable | Each call takes about 2 ms longer: `ssh NAME.omvm omvm-action id` went from 51 ms to 53 ms |
| SSH | Run the SSH proxy in its own process group, and have it hold the guest's output in memory while SSH does not read it | A stopped `ssh` (Ctrl-Z) no longer stalls the VM's other SSH connections and stop requests: libkrun stalls every vsock connection while one host socket is full | Memory up to SSH's channel window per stopped connection (about 2 MiB). `cp` and `ssh` unchanged within the variance |
| Host commands | In `omvm list`, read each disk's metadata once and buffer the output | Fewer system calls and writes | None |
| Host commands | Read host action request headers through a buffer instead of a byte at a time | Fewer system calls | None |
| Host commands | Process console log lines in batches without shifting the buffer per line | No copy per line | None |

## v0.2.0

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 38 | 34 | 45 |
| `omvm ssh` | 41 | 38 | 46 |
| `ssh NAME.omvm` to a stopped VM (starts it) | 234 | 227 | 241 |
| `omvm run` | 39 | 36 | 46 |
| `omvm cp` 256 MiB host to VM | 677 | 656 | 706 |
| `omvm cp` 256 MiB VM to host | 369 | 365 | 378 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` | 91 | 60 | 150 |
| `omvm start` | 186 | 181 | 189 |
| `omvm create --image` | 265 | 257 | 294 |
| `omvm delete -f` | 41 | 32 | 47 |
| `omvm image create` | 170 | 162 | 181 |
| `omvm create --no-image` | 233 | 224 | 260 |
| `omvm stop` (minimal) | 27 | 25 | 36 |
| `omvm start` (minimal) | 165 | 159 | 168 |
| `omvm image delete` | 28 | 26 | 49 |

### Measures

| Area | Measure | Effect | Trade-off |
| --- | --- | --- | --- |
| Create | Hard-link `base.img`, which is never written, into VMs and images | VMs share its blocks and the host's page cache | None |
| Data transfer | Raise the guest MTU to 65520 with TSO receive buffers, and pass it to passt too | Guest to host TCP went from about 370 MB/s to 1 GB/s, and host to guest port forwarding from about 730 MB/s to 1.17 GB/s | None |
| Data transfer | Give the SSH relay's socat a 256 KiB buffer instead of 8 KiB | Guest to host SSH about three times faster | None |
| Data transfer | Prefer AES-GCM for SSH to the guest | Faster than ChaCha20 with AES instructions | None |
| Packages | Set dpkg's `force-unsafe-io` and run `sync` once after each dpkg run | No sync per unpacked file | A crash during an install can break packages (see [filesystem](filesystem.md)) |

## v0.1.0

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 39 | 34 | 46 |
| `omvm ssh` | 43 | 38 | 45 |
| `ssh NAME.omvm` to a stopped VM (starts it) | 227 | 220 | 238 |
| `omvm run` | 41 | 36 | 47 |
| `omvm cp` 256 MiB host to VM | 994 | 967 | 1030 |
| `omvm cp` 256 MiB VM to host | 744 | 735 | 757 |
| `omvm list` | 3 | 3 | 4 |
| `omvm stop` | 91 | 62 | 134 |
| `omvm start` | 178 | 177 | 184 |
| `omvm create --image` | 286 | 271 | 288 |
| `omvm delete -f` | 42 | 31 | 52 |
| `omvm image create` | 180 | 167 | 186 |
| `omvm create --no-image` | 251 | 245 | 258 |
| `omvm stop` (minimal) | 28 | 25 | 28 |
| `omvm start` (minimal) | 164 | 158 | 167 |
| `omvm image delete` | 33 | 32 | 58 |

### Measures

| Area | Measure | Effect | Trade-off |
| --- | --- | --- | --- |
| Create | Prebuild the base. Each VM used to install OpenSSH and socat, fix file ownership, and log in for setup on its first boot | `create` to `ssh` went from 1,234 ms to 255 ms (Alpine base at the time) | `omvm init` takes about 25 s for the Ubuntu base |
| Create | Skip the setup SSH session when `init.sh` is empty | Included above | None |
| Create | Prepare keys and disks in parallel | Disk preparation went from about 130 ms to 45 ms | None |
| Boot | Poll the guest every 10 ms, and check only the SSH banner for readiness | `start` went from about 230 ms to 165 ms together with other changes | None |
| Stop | Poll for exit every 50 ms instead of fixed sleeps, and scan processes with shell tests instead of a fork per process | `stop` went from about 215 ms to 100 ms together with other changes | None |
| Stop | Run containerd apart from dockerd. dockerd checks on its own containerd only once a second | `stop` of a VM with Docker no longer takes over a second | None |
| Stop | Copy the base outside the freeze in `omvm image create` of a running VM; the lifecycle lock keeps it unchanged | The freeze went from 75 ms to 3 ms | None |
| Data transfer | Enlarge libslirp's socket buffers on macOS. Unix datagram sockets get only 4 KiB by default, and frames were dropped during bursts | No drops or provisioning timeouts | None |
| Data transfer | Read up to 64 guest frames per poll in the slirp relay | Guest to host about a third faster, with about a quarter less CPU time | None |
| Data transfer | Set `nodelay` on the SSH relay | No Nagle delay on each SSH handshake round trip | None |
| Packages | Build the apt package cache in memory | About 100 MB less per overlay | `apt` rebuilds the cache on each run |

## Remaining costs

Part of the boot time is outside omvm's control: about 35 ms of early kernel boot before printk time 0 (libkrun and libkrunfw), and about 4 ms per GiB of guest memory. Ubuntu 26.04's coreutils are a 10 MB uutils multicall binary, so the first `mkdir` or `install` costs about 3 ms.

A new VM's `create` links `omvm` into the VM directory, and macOS can take about 20 ms on its first exec (`create --no-image` 135 ms to 155 ms).

The Ubuntu base costs a little more than the Alpine base it replaced: `create` +30 ms, `start` +15 ms, `ssh` +3 to 8 ms. Package installs are where they differ most (`apt-get update` takes about 6 s the first time).

Private networks pass about 400,000 small frames a second between two VMs with 2 vCPUs. The sending guest's vCPU and libkrun's virtio-net worker are busy; the `omvm-lan` thread spends most of its time in `recvfrom` and `write`, one frame each, and macOS has no `recvmmsg`.

## Experiments not adopted

| Experiment | Result |
| --- | --- |
| Pre-populating KVM memory mappings | Linux start went from 1,840 ms to 950 ms in nested KVM. Needs a custom libkrun and raises resident memory |
| Shortening the SSH banner wait to 25 ms | 950 ms to 810 ms. Risks closing connections repeatedly under load |
| Handing the banner probe's socket to OpenSSH | Slower |
| Polling the host more often than every 10 ms, running the relays with nice | No gain |
| Checking for process exit at shutdown every 10 ms instead of 50 ms | No gain |
| Checking for dockerd's exit in the Docker stop hook every 10 ms instead of 50 ms | No change in the median (58 ms); the time is dockerd's own shutdown |
| `rcu_expedited`, `pci=off`, `acpi=off`, `ia32_emulation=0`, and similar kernel parameters | No gain, or within the variance |
| `CONFIG_DEFERRED_STRUCT_PAGE_INIT` | No gain; the work moves later |
| DAX for virtio-fs, free page reporting off | No gain |
| Prefetching guest binaries | About 1 ms |
| A reader thread in the SSH proxy, instead of `poll` only while SSH does not read | `omvm cp` 256 MiB VM to host went from 373 ms to 405 ms |
| Lowering `read_ahead_kb` on the guest disks | About 78 ms slower; the write itself is slow |
| 128 to 512 MiB of memory, or 2 vCPUs | No consistent gain; 2 vCPUs was slower |
| Two threads for `MADV_POPULATE_WRITE`, `TCP_QUICKACK` | No gain |
| libslirp instead of passt on Linux | In nested KVM, 2 GiB over TCP: guest to host 717 to 189 MB/s, host to guest through `-p` 285 to 195 MB/s, guest to host through `-p` 728 to 236 MB/s. Larger socket buffers made no difference |
