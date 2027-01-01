# Performance

English | [日本語](ja/performance.md)

This page records how omvm was made fast: what was adopted, its trade-offs, and what was tried and dropped. Unless noted, figures were measured on an Apple M5 with macOS, up to v0.6.0 with libkrun 1.19.8 and since then with libkrun 2.0.0.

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
| `omvm ssh` | 49 | 33 | 77 |
| `omvm ssh` to a stopped VM (starts it) | 116 | 109 | 123 |
| `omvm run` | 43 | 33 | 66 |
| `omvm exec NAME -- omvm-action id` (first host action) | 140 | 122 | 432 |
| `omvm exec NAME -- omvm-action id` (second host action) | 44 | 39 | 74 |
| `omvm cp` 256 MiB host to VM | 606 | 589 | 647 |
| `omvm cp` 256 MiB VM to host | 409 | 398 | 469 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` after use | 81 | 78 | 141 |
| `omvm stop` 1 s after `omvm start` | 61 | 56 | 66 |
| `omvm start` | 58 | 57 | 59 |
| `omvm create --image` | 80 | 78 | 117 |
| `omvm delete -f` | 20 | 19 | 21 |
| `omvm image create` | 25 | 22 | 29 |
| `omvm create --no-image` | 63 | 61 | 66 |
| `omvm stop` (minimal) | 14 | 14 | 15 |
| `omvm start` (minimal) | 51 | 48 | 57 |
| `omvm delete -f` (minimal) | 7 | 6 | 7 |
| `omvm image delete` | 14 | 14 | 33 |

## v0.8.0

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 49 | 33 | 77 |
| `omvm ssh` to a stopped VM (starts it) | 116 | 109 | 123 |
| `omvm run` | 43 | 33 | 66 |
| `omvm exec NAME -- omvm-action id` (first host action) | 140 | 122 | 432 |
| `omvm exec NAME -- omvm-action id` (second host action) | 44 | 39 | 74 |
| `omvm cp` 256 MiB host to VM | 606 | 589 | 647 |
| `omvm cp` 256 MiB VM to host | 409 | 398 | 469 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` after use | 81 | 78 | 141 |
| `omvm stop` 1 s after `omvm start` | 61 | 56 | 66 |
| `omvm start` | 58 | 57 | 59 |
| `omvm create --image` | 80 | 78 | 117 |
| `omvm delete -f` | 20 | 19 | 21 |
| `omvm image create` | 25 | 22 | 29 |
| `omvm create --no-image` | 63 | 61 | 66 |
| `omvm stop` (minimal) | 14 | 14 | 15 |
| `omvm start` (minimal) | 51 | 48 | 57 |
| `omvm delete -f` (minimal) | 7 | 6 | 7 |
| `omvm image delete` | 14 | 14 | 33 |

### Measures

| Area | Measure | Effect | Trade-off |
| --- | --- | --- | --- |
| SSH | Remove the SSH proxy's own process group and its in-memory buffer. libkrun 2.0 no longer stalls the VM's other vsock connections while one host socket is full | `cp` unchanged within the variance | A stopped `ssh` (Ctrl-Z) holds up only its own connection |
| Private networks | Compare membership and IPs per network instead of building every VM's `/etc/hosts` twice. Check a set of assigned and retired addresses when allocating an IP. Count peers once for short aliases on multiple networks | See below | Temporary sets for comparison and allocation |
| Private networks | Lock writes to `networks.conf` separately from disk operations | On Linux, `network create` took 86.94 → 1.86 ms during `import` of a VM with 16 MiB of random data, 2.28 → 2.23 ms alone (medians of 30 runs each) | One more lock file |
| DNS | Parse the host's `/etc/hosts` only on change and look up names in an index | On an Apple M2, a miss in 1,024 lines took 48.26 → 0.07 µs, excluding metadata checks and DNS traffic (median of nine batches of 2,048) | Keeps an index of names and addresses |
| NAT | Index UDP forwards by listener and source. Recompute UDP and ping expiry times only when the earliest deadline arrives | On an Apple M2, delivery from loopback through the NAT to the guest-side socket took 24.36 → 19.32 µs cycling through 1,024 UDP sources (median of nine batches of 4,096), 15.45 → 15.17 µs with one source | An extra reverse index. Extending a deadline can cause one wakeup at the old deadline |

### Joining a private network

On an Apple M2, `omvm update target --network lan` added one VM to a network of simulated stopped VMs. Medians of ten runs each, alternating which build ran first. No SSH updates to running guests.

| VMs after joining | Before | After |
| ---: | ---: | ---: |
| 4 | 3.59 ms | 3.56 ms |
| 32 | 4.42 ms | 3.67 ms |
| 128 | 22.71 ms | 4.84 ms |
| 250 | 104.60 ms | 6.17 ms |
| 500 | 677.53 ms | 9.05 ms |

## v0.7.0

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 49 | 34 | 80 |
| `omvm ssh` to a stopped VM (starts it) | 113 | 108 | 118 |
| `omvm run` | 42 | 32 | 64 |
| `omvm exec NAME -- omvm-action id` (first host action) | 138 | 126 | 351 |
| `omvm exec NAME -- omvm-action id` (second host action) | 46 | 39 | 64 |
| `omvm cp` 256 MiB host to VM | 608 | 587 | 619 |
| `omvm cp` 256 MiB VM to host | 407 | 385 | 414 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` after use | 84 | 81 | 89 |
| `omvm stop` 1 s after `omvm start` | 53 | 49 | 56 |
| `omvm start` | 58 | 56 | 63 |
| `omvm create --image` | 79 | 76 | 121 |
| `omvm delete -f` | 19 | 19 | 21 |
| `omvm image create` | 25 | 18 | 29 |
| `omvm create --no-image` | 63 | 58 | 72 |
| `omvm stop` (minimal) | 15 | 12 | 28 |
| `omvm start` (minimal) | 50 | 49 | 56 |
| `omvm delete -f` (minimal) | 7 | 6 | 7 |
| `omvm image delete` | 14 | 13 | 34 |

### Measures

The effects compare medians of 10 or 15 runs with libkrun 2.0.0 before and after each measure.

| Area | Measure | Effect | Trade-off |
| --- | --- | --- | --- |
| Boot | Share the boot root read-only with libkrun 2.0's `Always` cache policy, so that the guest keeps file data across opens | `start` went from 76 ms to 59 ms, and `start` (minimal) from 65 ms to 50 ms. On Linux in nested KVM, `start` (minimal) went from 3,203 ms to 2,161 ms | None. Nothing changes the boot root while the VM runs |
| Boot | On Linux, ask libkrun 2.0 for transparent huge pages for guest memory when the kernel supports them | On x86_64 in nested KVM, `start` (minimal) went from 1,334 ms to 1,224 ms | The worker's resident memory after boot is about 10 MiB larger |
| Stop | Start dockerd through `flock` in the Docker start hook, and wait for the lock in the stop hook instead of checking for dockerd's exit every 50 ms | `stop` 1 s after `start` went from 111 ms to 53 ms, and `stop` after use from 139 ms to 84 ms (30 runs) | One more waiting process while dockerd runs |

## v0.6.0

### Figures

Up to v0.5.0, the `omvm delete -f` row combined the VM with Docker and the minimal VM.

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 41 | 35 | 48 |
| `omvm ssh` to a stopped VM (starts it) | 169 | 162 | 175 |
| `omvm run` | 39 | 34 | 45 |
| `omvm exec NAME -- omvm-action id` (first host action) | 134 | 128 | 351 |
| `omvm exec NAME -- omvm-action id` (second host action) | 48 | 38 | 57 |
| `omvm cp` 256 MiB host to VM | 610 | 554 | 661 |
| `omvm cp` 256 MiB VM to host | 373 | 362 | 380 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` after use | 130 | 74 | 139 |
| `omvm stop` 1 s after `omvm start` | 59 | 51 | 129 |
| `omvm start` | 119 | 117 | 123 |
| `omvm create --image` | 148 | 142 | 189 |
| `omvm delete -f` | 20 | 19 | 32 |
| `omvm image create` | 97 | 71 | 116 |
| `omvm create --no-image` | 124 | 120 | 158 |
| `omvm stop` (minimal) | 14 | 10 | 15 |
| `omvm start` (minimal) | 111 | 110 | 112 |
| `omvm delete -f` (minimal) | 6 | 6 | 7 |
| `omvm image delete` | 14 | 13 | 16 |

## v0.5.0

### Figures

| Command | Median (ms) | Min (ms) | Max (ms) |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 42 | 36 | 49 |
| `omvm ssh` to a stopped VM (starts it) | 176 | 168 | 182 |
| `omvm run` | 41 | 35 | 46 |
| `omvm exec NAME -- omvm-action id` (first host action) | 136 | 132 | 181 |
| `omvm exec NAME -- omvm-action id` (second host action) | 49 | 42 | 58 |
| `omvm cp` 256 MiB host to VM | 588 | 546 | 684 |
| `omvm cp` 256 MiB VM to host | 374 | 368 | 380 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` after use | 124 | 67 | 135 |
| `omvm stop` 1 s after `omvm start` | 56 | 49 | 122 |
| `omvm start` | 121 | 117 | 126 |
| `omvm create --image` | 142 | 140 | 182 |
| `omvm delete -f` | 13 | 6 | 22 |
| `omvm image create` | 83 | 59 | 112 |
| `omvm create --no-image` | 124 | 120 | 137 |
| `omvm stop` (minimal) | 11 | 10 | 15 |
| `omvm start` (minimal) | 109 | 108 | 111 |
| `omvm image delete` | 14 | 14 | 31 |

### Measures

The effects compare medians with v0.4.1 measured the same way.

| Area | Measure | Effect | Trade-off |
| --- | --- | --- | --- |
| Create | Link the worker's `omvm` into `$OMVM_HOME/.bin/` once per binary instead of into each VM directory | New VMs no longer pay macOS's first exec through a new link (about 20 ms) | Binaries of older builds remain until a `start` or `delete` finds no worker running them |
| Create | Clone empty `overlay.img` and `storage.img` of the default size from `$OMVM_HOME/.templates/` instead of formatting them | No `mke2fs` per disk. `create --no-image` went from 165 ms to 126 ms together with the measure above | Other sizes are still formatted |
| Create | In `create --image`, copy the base and the overlay in parallel | `create --image` went from 171 ms to 143 ms together with the measures above | None |
| Create | Strip the boot root down to BusyBox, musl, and the applets `omvm-init` uses | `delete -f` went from 38 ms to 14 ms, and `image delete` from 28 ms to 14 ms | `omvm-init` can run only those applets before `pivot_root`. Applies to bases built by this release |
| Start | Start the NAT child before loading libkrun, and wait on a pipe until it has bound its ports | The NAT binds its ports while libkrun is configured | None |
| Start | Ask the SSH agent for its keys over `SSH_AUTH_SOCK` instead of running `ssh-add -L` | One exec fewer when starting a `--ssh-agent` VM | None |
| Boot | Mount the three disks during the network setup, and prepare the guest's `/run`, `/tmp`, keys, host actions, and `sshd_config` with BusyBox before `pivot_root` | No first exec of Ubuntu's 10 MB uutils coreutils (about 3 ms) | None |
| Boot | Run `/omvm-init services` only with the SSH agent, private networks, names to remove from `/etc/hosts`, or `start.d` hooks, and start `sshd` directly otherwise | `start` went from 135 ms to 120 ms, `start` (minimal) from 126 ms to 111 ms, and `ssh NAME.omvm` to a stopped VM from 193 ms to 169 ms, together with the measures above | None |
| Boot | Start the stop and freeze relays after `sshd`, and leave an unchanged `/etc/resolv.conf` alone | The relays do not compete with `sshd` for the vCPU. No copy-up of `/etc/resolv.conf` to the overlay | Stop requests are refused until the relay starts; the host retries them |
| Boot | Wait for SSH readiness on one connection instead of reconnecting every 200 ms, and have the guest's SSH relay retry `sshd` at 1 ms intervals until it listens | Relays retrying for a second per connection no longer pile up and compete with the boot for a 1 vCPU guest's CPU. On Linux in nested KVM, concurrent `start`s went from 25 s to 9 s for 3 VMs, and from the 30 s timeout to 13 s for 4 | None |
| Stop | Wait for the worker and the NAT to release their locks with a blocking `flock` in a thread instead of polling every 10 ms | `stop` after use went from 151 ms to 100 ms, and `stop` (minimal) from 29 ms to 13 ms, together with the measure below | One thread per wait |
| Stop | Skip `stop.d` when it has no hooks, and `sync` only if an unmount fails | One `nsenter` and two `sync` fewer | None |
| Stop | Stop VMs in parallel in `stop --all` and `delete --all`, up to half the host's CPU count at a time | Compared with one VM at a time: with 4 VMs with Docker, `stop --all` went from 175 ms to 61 ms, and with 8 from 329 ms to 149 ms. `delete --all -f` of 8 went from 297 ms to 276 ms. On Linux in nested KVM with 4 CPUs, `stop --all` of 4 minimal VMs went from 1,074 ms to 896 ms | None |
| Host actions | In the guest client, read the UUID, UID, and GID with shell builtins instead of `cat`, `mktemp`, and `id`, skip the input when stdin is empty, and read only the status line. On the host, give the action an empty stdin without a writer thread, and close inherited descriptors with `close_range` on Linux | `ssh NAME.omvm omvm-action id` went from 57 ms to 49 ms | None |
| Host actions | Take the action `PATH` from the host user's login shell on the first action after the VM starts, and reuse it until the VM stops | Actions get the `PATH` from the shell's startup files even when an SSH client such as Zed started the VM without them | The first action of a VM takes about 90 ms longer: 136 ms, against 49 ms for the second |
| Data transfer | Give `ssh.sock` 1 MiB socket buffers, relay in 256 KiB chunks, and pass `-X buffer=261120 -X nrequests=128` to `scp` | `omvm cp` 256 MiB host to VM went from 678 ms to 602 ms | None |
| Network | Replace gvproxy with a built-in IPv4 NAT that runs per VM as an `omvm __nat` child | Compared with gvproxy measured in the same session, TCP (one stream) went from 25.4 to 35.7 Gbit/s guest to host, 12.0 to 38.3 Gbit/s host to guest, 12.0 to 37.6 Gbit/s host to guest through `-p`, and 24.1 to 33.1 Gbit/s guest to host through `-p`. The median TCP round trip went from 69 µs to 49 µs, and a cached DNS answer from 280 µs to 33 µs. The NAT's resident memory went from 24 MiB to 2.1 MiB before a transfer, and from 157 MiB to 6.8 MiB after. Command times are unchanged | No NAT control API |
| SSH | Exec `ssh` and `scp` from `omvm ssh`, `run`, and `cp`, and run `ProxyCommand` through `/bin/sh` instead of the user's shell | `omvm ssh` went from 47 ms to 39 ms, and `omvm run` from 43 ms to 38 ms | None |
| SSH | Raise the guest's SSH relay backlog from 5 to 128, and `sshd`'s `MaxStartups` from the default 10:30:100 to 1024:30:1024 | Concurrent connections are no longer reset or dropped past ten unauthenticated ones. On Linux in nested KVM, all 320 SSH connections to one VM, 64 at a time, succeeded instead of 27 | None |

## v0.4.1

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
| `rcu_expedited`, `pci=off`, `acpi=off`, `ia32_emulation=0`, and similar kernel parameters | No gain, or within the variance |
| `CONFIG_DEFERRED_STRUCT_PAGE_INIT` | No gain; the work moves later |
| DAX for virtio-fs, free page reporting off | No gain |
| Prefetching guest binaries | About 1 ms |
| A reader thread in the SSH proxy, instead of `poll` only while SSH does not read | `omvm cp` 256 MiB VM to host went from 373 ms to 405 ms |
| Lowering `read_ahead_kb` on the guest disks | About 78 ms slower; the write itself is slow |
| 128 to 512 MiB of memory, or 2 vCPUs | No consistent gain; 2 vCPUs was slower |
| Two threads for `MADV_POPULATE_WRITE`, `TCP_QUICKACK` | No gain |
| libslirp instead of passt on Linux | In nested KVM, 2 GiB over TCP: guest to host 717 to 189 MB/s, host to guest through `-p` 285 to 195 MB/s, guest to host through `-p` 728 to 236 MB/s. Larger socket buffers made no difference |
| OpenSSH's `ControlMaster` and `ControlPersist` | The second and later `ssh`, `omvm ssh`, `omvm run`, and host actions took 7 to 16 ms. Each VM keeps an `ssh` and an `omvm __proxy` process and a control socket |
| Connecting the `omvm-lan` socket to the only peer, to skip the address lookup per frame | On Linux, a connected Unix datagram socket refuses datagrams from other sockets, so a VM that starts later cannot reach it |
| Loading libkrun with `RTLD_LAZY` | A symbol missing from libkrun's dependencies fails when called instead of at load |
| Detecting a Git repository with shell tests in the host action client before running `git` | One `git` exec fewer outside repositories. Reimplements part of Git's repository discovery |
| Retrying the SSH relay at 10 ms intervals | Faster concurrent `start`s in nested KVM. On macOS, the relay connects up to 10 ms after `sshd` starts listening: `ssh NAME.omvm` to a stopped VM went from 169 ms to 183 ms |
| Stopping as many VMs in parallel as the host has CPUs, or more, in `stop --all` | On Linux in nested KVM with 4 CPUs, `stop --all` of 4 minimal VMs, all at once, went from 1,074 ms to 1,299 ms, and of 8 from 2,062 ms to 5,375 ms |
| libkrun 2.0's virtio-PCI transport on x86_64 Linux instead of virtio-MMIO | In nested KVM, 4 KiB direct reads in the guest went from 50 MB/s to 37 MB/s. `/dev/vsock` appeared after `omvm-init` started its relays, so stop requests did not reach the guest |
| libkrun 2.0's parallel reads on virtio-blk | No change in `start` on Linux in nested KVM (3,203 ms and 3,217 ms) |
| Exposing the invariant TSC on x86_64, so that the guest uses `tsc` instead of `kvm-clock` | No change in `start` or in `clock_gettime` in the guest (about 30 ns) |
| Passing a running VM's `ssh.sock` directly to OpenSSH with `ProxyUseFdpass` | On an Apple M2, `cp` of 256 MiB took 796 → 794 ms to the VM and 570 → 550 ms from it (medians of six runs each), with high variance |
| Running `sync -f /home` alongside the Docker stop hook | On an Apple M2, `stop` right after writing 256 MiB to `/home/ubuntu` took 226 → 228 ms (medians of eight runs each) |
