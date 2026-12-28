# Networking

English | [日本語](ja/network.md)

The host and guest are connected in two ways.

- virtio-net: the guest's IP network, used for outbound traffic, `-p` port forwarding, and [private networks](#private-networks).
- vsock: a channel between the host and guest only, used for SSH, stop requests, disk freezing, the SSH agent, and host actions.

## NAT

With NAT disabled, omvm does not start its NAT child or attach a NAT NIC. It keeps vsock for SSH and control operations without enabling libkrun's vsock-based IP networking (TSI). Rescue mode honors the VM's NAT setting and does not attach private NICs.

omvm records the DNS line it writes to `/etc/resolv.conf`. With NAT disabled, it removes the file only if it still contains exactly that line and is not a symlink.

Without a record, omvm recognizes only a regular file containing exactly the DNS line for the subnet selected at startup ([`OMVM_NAT_SUBNET`](usage.md#environment-variables)). Other files, including DNS settings from a different custom subnet, are kept and recorded as not owned by omvm. Specifying the original subnet on a later boot with NAT disabled does not make them eligible for removal.

## virtio-net

```text
guest                      worker (omvm __worker)          host
eth0 ─ virtio-net ─ libkrun ─ connected Unix datagrams ─ omvm __nat ─ ordinary sockets ─ outside
```

On Linux and macOS, one `omvm __nat` child per VM provides user-mode NAT. libkrun exchanges Ethernet frames with it as datagrams over a connected Unix socket pair, one frame each. The worker passes the child the socket and the NAT lease. When the worker exits, the lifetime pipe closes and the child exits. No filesystem socket or external NAT executable is used.

### Addresses

| | Default address |
| --- | --- |
| Guest | 10.0.2.15/24 |
| Gateway and DNS | 10.0.2.2 |

`/omvm-init` configures `eth0`, the default route, and `/etc/resolv.conf` without DHCP. IPv6 is not used. Set [`OMVM_NAT_SUBNET`](usage.md#environment-variables) to change the subnet. The MTU is 65520. The gateway also answers for the subnet's other addresses and forwards them to the host's network, so a host network that overlaps the subnet stays reachable except at the guest and gateway addresses.

New flows to the host's own addresses, such as its loopback and LAN addresses, and to the guest's own address are dropped with Communication Administratively Prohibited. The gateway handles standard DNS queries on TCP and UDP port 53. It answers A queries for `host.omvm.internal` with the gateway address, and A and AAAA queries for names in the host’s `/etc/hosts` from that file. Other queries go to the name servers in the host’s `/etc/resolv.conf` on Linux, and to the system resolver on macOS, which follows per-domain DNS settings such as a VPN’s. If the system resolver finds no record of the queried type, the answer is NXDOMAIN only when the name has no IPv4 or IPv6 address either. It caches UDP responses until their TTL expires. It does not expose a NAT control API. ICMP echo to destinations outside the gateway requires the host to allow unprivileged ping sockets.

Each guest port keeps one host port for every destination: TCP connections from a guest port share a host port, and a guest UDP port receives datagrams only from the addresses and ports it sent to. A UDP mapping expires after 5 minutes without traffic, and an ICMP echo identifier after 60 seconds. When the outbound UDP table is full, a new guest port replaces the least recently used mapping. UDP datagrams and ICMP echo leave with the guest's TTL less one and its DF bit.

The gateway answers with ICMP errors: Time Exceeded for a TTL of 1 or less, Port Unreachable for a gateway UDP port without a service, Protocol Unreachable for another protocol to the gateway, and Communication Administratively Prohibited when the NAT carries no such protocol or has no room for a new flow. On Linux, the ICMP errors that the host receives for the guest's UDP, ICMP echo and TCP connection attempts reach the guest. Unprivileged processes on macOS cannot read them.

### Port forwarding

`-p HOST:GUEST` (or `-p HOST:GUEST/tcp`) forwards TCP, and `-p HOST:GUEST/udp` forwards UDP. Both listen only on `127.0.0.1:HOST` and forward to port `GUEST` in the guest. TCP and UDP can use the same host port number.

On a stopped VM, use `omvm update NAME --remove-port HOST/udp` to remove a UDP mapping. `--remove-port HOST` and `--remove-port HOST/tcp` remove only TCP.

Use inclusive ranges of the same length to forward several ports at once. For example, `-p 5000-5001:6000-6001/udp` maps `5000` to `6000` and `5001` to `6001`. Ranges also work for TCP. To remove both UDP mappings, use `--remove-port 5000-5001/udp`. Each range can contain up to 1024 ports.

### Host ports

`--host-port PORT` (or `PORT/tcp`) and `--host-port PORT/udp` let the guest reach `127.0.0.1:PORT` on the host at the gateway, `host.omvm.internal:PORT`. Ranges such as `--host-port 8000-8001` work as for `-p`. Remove a host port from a stopped VM with `omvm update NAME --remove-host-port PORT[/udp]`.

## vsock

libkrun connects guest vsock ports to Unix sockets on the host. From the guest, the host is CID 2. socat does the relaying in the guest.

| Port | Host socket | Connecting side | Purpose |
| --- | --- | --- | --- |
| 22 | `<VM>/ssh.sock` | Host | SSH. The guest's socat relays to sshd on `127.0.0.1:22` |
| 6002 | `<VM>/ctl.sock` | Host | Stop requests |
| 6003 | `<VM>/freeze.sock` | Host | Freezing `overlay.img` to save an image |
| 6001 | `<VM>/agent.sock` | Guest | SSH agent (`--ssh-agent`), relayed from the guest's `/run/ssh-agent.sock` to the host's `SSH_AUTH_SOCK` |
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

A VM has a NIC for each of its private networks, in addition to the NAT NIC if enabled. `/omvm-init` finds each by its MAC address (`02:00:` followed by the four bytes of the IPv4 address) and configures its MTU and address, with only its subnet's route. sshd listens on `127.0.0.1` and on the NAT address if present, not on private addresses.

The worker's `omvm-lan` thread forwards the frames itself, so nothing needs root privileges or runs apart from the VMs' workers: no TAP device, bridge, daemon, or host IP routing is involved. It sends a frame to the worker of the VM with the destination MAC address on the same network, and broadcasts to the running workers on that network. Frames for unknown addresses are dropped, and so are a frame whose source MAC address is not the NIC's and an ARP packet whose sender is not the NIC's own MAC and IPv4 address. A worker never forwards between its own networks. Frames that a busy or stopped receiver cannot take are dropped.

Workers send each other the frames as datagrams between their `<VM>/net.sock` sockets. The socket pairs to libkrun are datagram sockets too, on both OSes. A receiver passes on only frames from the socket of the VM with the source MAC address.

A worker's peers are the VMs on its networks whose `lease` is held. A starting worker sends each of them an empty datagram, after which they read the peers again. In case that datagram is lost, a worker also reads its peers again, at most once a second, on a frame from an unknown worker and on a broadcast or unknown destination from its guest. A sender drops a peer that refuses a frame once its lease is free. A peer that restarts keeps its socket path.

With no daemon to answer DNS, names reach `/etc/hosts` between `# BEGIN omvm networks` and `# END omvm networks`; other lines are kept. `/omvm-init` writes them at boot; a VM on a network fails to start if it cannot. After a change, the CLI runs the same script (`guest/omvm-hosts`) with `sudo` over SSH in each running VM whose names change, up to three at a time, without the setup lock that `start.d` hooks and `omvm run` hold. The script keeps a newer generation of the settings written since the guest booted, so concurrent changes never leave older names behind. The generation each guest got last is in `<VM>/hosts-generation`: after `start`, `create`, or a start by `ProxyCommand`, the CLI takes it from the line that `/omvm-init` logs to the console once it has written the names, and updates write it. An address that a VM leaves goes to another VM only once every running VM on its network has a later generation, so no old name points at it.
