# Networking

English | [日本語](ja/network.md)

The host and guest are connected in two ways.

- virtio-net: the guest's IP network, used for outbound traffic, `-p` port forwarding, and [private networks](#private-networks).
- vsock: a channel between the host and guest only, used for SSH, stop requests, disk freezing, the SSH agent, and host actions.

## virtio-net

```text
guest                      worker (omvm __worker)          host
eth0 ─ virtio-net ─ libkrun ─ Unix datagrams ─ gvproxy ─ ordinary sockets ─ outside
```

On both Linux and macOS, one gvproxy process per VM provides user-mode NAT. libkrun exchanges Ethernet frames with it as Unix datagrams, one frame each, using gvproxy's vfkit mode (vfkit itself is not used). The worker's end is `nat.sock` in the VM directory. gvproxy exits when the worker exits.

### Addresses

| | Default address |
| --- | --- |
| Guest | 10.0.2.15/24 |
| Gateway and DNS | 10.0.2.2 |

`/omvm-init` configures `eth0`, the default route, and `/etc/resolv.conf` without DHCP. IPv6 is not used. Set [`OMVM_NAT_SUBNET`](usage.md#environment-variables) to change the subnet. The MTU is 65520.

The gateway address is not translated to the host's loopback, so the guest cannot reach services listening on the host's `127.0.0.1`. gvproxy's port-forwarding API on the gateway requires a token generated at each start, which the guest does not get.

### Port forwarding

`-p HOST:GUEST` (or `-p HOST:GUEST/tcp`) forwards TCP, and `-p HOST:GUEST/udp` forwards UDP. Both listen only on `127.0.0.1:HOST` and forward to port `GUEST` in the guest. TCP and UDP can use the same host port number.

On a stopped VM, use `omvm update NAME --remove-port HOST/udp` to remove a UDP mapping. `--remove-port HOST` and `--remove-port HOST/tcp` remove only TCP.

Use inclusive ranges of the same length to forward several ports at once. For example, `-p 5000-5001:6000-6001/udp` maps `5000` to `6000` and `5001` to `6001`. Ranges also work for TCP. To remove both UDP mappings, use `--remove-port 5000-5001/udp`. Each range can contain up to 1024 ports.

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

## Private networks

See [usage](usage.md#private-networks) for the commands and names.

```text
Guest A                       Worker A            Worker B                      Guest B
eth1 ─ virtio-net ─ libkrun ─ socket pair ─ omvm-lan ═ Unix datagrams ═ omvm-lan ─ socket pair ─ libkrun ─ virtio-net ─ eth1
```

A VM has one more NIC for each of its networks, after `eth0`. `/omvm-init` finds each by its MAC address (`02:00:` followed by the four bytes of the IPv4 address) and gives it the address with only its subnet's route, at the same MTU as `eth0`. The default route and `/etc/resolv.conf` stay on `eth0`. sshd listens only on `127.0.0.1` and the NAT address.

The worker's `omvm-lan` thread forwards the frames itself, so nothing needs root privileges or runs apart from the VMs' workers: no TAP device, bridge, daemon, or host IP routing is involved. It sends a frame to the worker of the VM with the destination MAC address on the same network, and broadcasts to the running workers on that network. Frames for unknown addresses are dropped, and so is a frame whose source MAC address is not the NIC's. A worker never forwards between its own networks. Frames that a busy or stopped receiver cannot take are dropped.

Workers send each other the frames as datagrams between their `<VM>/net.sock` sockets. The socket pairs to libkrun are datagram sockets too, on both OSes. A receiver passes on only frames from the socket of the VM with the source MAC address.

A worker's peers are the VMs on its networks whose `lease` is held. A starting worker sends each of them an empty datagram, after which they read the peers again. In case that datagram is lost, a worker also reads its peers again, at most once a second, on a frame from an unknown worker and on a broadcast or unknown destination from its guest. A sender drops a peer that refuses a frame once its lease is free. A peer that restarts keeps its socket path.

With no daemon to answer DNS, names reach `/etc/hosts` between `# BEGIN omvm networks` and `# END omvm networks`; other lines are kept. `/omvm-init` writes them at boot; a VM on a network fails to start if it cannot. After a change, the CLI runs the same script (`guest/omvm-hosts`) with `sudo` over SSH in each running VM whose names change, one at a time, without the setup lock that `start.d` hooks and `omvm run` hold. The script keeps a newer generation of the settings written since the guest booted, so concurrent changes never leave older names behind. The generation each guest got last is in `<VM>/hosts-generation`: after `start`, `create`, or a start by `ProxyCommand`, the CLI takes it from the line that `/omvm-init` logs to the console once it has written the names, and updates write it. An address that a VM leaves goes to another VM only once every running VM on its network has a later generation, so no old name points at it.
