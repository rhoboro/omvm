# Networking

English | [日本語](ja/network.md)

The host and guest are connected in two ways.

- virtio-net: the guest's IP network, used for outbound traffic and `-p` port forwarding.
- vsock: a channel between the host and guest only, used for SSH, stop requests, disk freezing, the SSH agent, and host actions.

## virtio-net

```text
Guest                      Worker (omvm __worker)                 Host
eth0 ─ virtio-net ─ libkrun ─ Unix socket pair ─ passt / libslirp ─ ordinary sockets ─ outside
```

libkrun writes the Ethernet frames the guest sends to a Unix socket. A user-mode NAT on the other end parses them and relays the traffic over ordinary TCP/UDP sockets on the host.

| | Linux | macOS |
| --- | --- | --- |
| NAT | passt (child process) | libslirp (thread in the worker) |
| Socket | Stream | Datagram |
| Implementation | `src/vmm/passt.rs` | `src/vmm/slirp.rs` |

passt exits on EOF of the socket held by the worker, so it does not outlive a killed worker. libslirp ends with the worker.

### Addresses

Both NATs use the same fixed IPv4 addresses as QEMU user-mode networking. They are defined in `src/vmm/mod.rs`, and the worker writes them at the top of `/omvm-init`.

| | Address |
| --- | --- |
| Guest | 10.0.2.15/24 |
| Gateway | 10.0.2.2 |
| DNS | 10.0.2.3 (forwarded to the host's resolver) |

The MTU is 65520, the largest both NATs support. At 1500, the NAT's per-frame work limits TCP throughput.

`/omvm-init` configures `eth0`, the default route, and `/etc/resolv.conf` without DHCP. IPv6 is not used.

The gateway address is not translated to the host's loopback (`--no-map-gw` in passt, `disable_host_loopback` in libslirp). The guest cannot reach services listening on the host's `127.0.0.1`.

### Port forwarding

`-p HOST:GUEST` forwards TCP connections to `127.0.0.1:HOST` on the host to port `GUEST` in the guest. Other hosts cannot connect. It is configured with `-t` in passt and `slirp_add_hostfwd` in libslirp.

## vsock

libkrun connects guest vsock ports to Unix sockets on the host. From the guest, the host is CID 2. socat does the relaying in the guest.

| Port | Host socket | Connecting side | Purpose |
| --- | --- | --- | --- |
| 22 | `<VM>/ssh.sock` | Host | SSH. The guest's socat relays to sshd on `127.0.0.1:22` |
| 6002 | `<VM>/ctl.sock` | Host | Stop requests |
| 6003 | `<VM>/freeze.sock` | Host | Freezing `overlay.img` to save an image |
| 6001 | `SSH_AUTH_SOCK` | Guest | SSH agent (`--ssh-agent`), relayed from the guest's `/run/ssh-agent.sock` |
| 6004 | `<VM>/action.sock` | Guest | Host actions (`--actions`) |

For ports the host connects to, libkrun creates the socket. For ports the guest connects to, it connects to an existing socket (the SSH agent or the worker's server for host actions).

See [filesystem.md](filesystem.md) for what the guest does on stop and freeze.

Because SSH goes over vsock, no port needs to be assigned per VM. The host's `ssh` connects to `ssh.sock` through `ProxyCommand` (`omvm __proxy`).
