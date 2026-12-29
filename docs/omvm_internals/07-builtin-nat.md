# Chapter 7: The Built-in IPv4 NAT Stack — `crates/omvm-nat`

English | [日本語](../ja/omvm_internals/07-builtin-nat.md)

Chapter 6 showed how `omvm __worker` spawns the `omvm __nat` child process and passes it a connected Unix datagram socket. This chapter explores `crates/omvm-nat`, the self-contained user-space IPv4 NAT stack that runs inside `omvm __nat`.

`omvm-nat` owns the sockets and event loop. `omvm-sansio-netstack` handles packets and protocol state without I/O or external dependencies. See [performance.md](../performance.md) for measurements.

## 7.1 Background: Socket-Based NAT Architecture

```mermaid
graph LR
    subgraph Guest["Guest OS (10.0.2.15)"]
        GApp["Apps (curl / apt / ssh)"]
        GStack["Guest Linux TCP/IP stack"]
    end

    subgraph NatProc["omvm __nat (crates/omvm-nat)"]
        Wire["wire: Ethernet / ARP / IPv4 / fragmentation"]
        Tcp["tcp: TCP state machine, windows, RTO, NewReno"]
        Udp["udp: UDP port mapping & endpoint filtering"]
        Icmp["icmp: Echo & IP_RECVERR error translation"]
        Dns["dns: hosts / TTL cache / mDNSResponder"]
    end

    subgraph Host["Host OS Kernel"]
        HSock["Unprivileged sockets<br/>(TcpStream / UdpSocket / Ping)"]
    end

    GApp <--> GStack
    GStack <-->|"L2 frames<br/>(UnixDatagram)"| Wire
    Wire <--> Tcp
    Wire <--> Udp
    Wire <--> Icmp
    Tcp <--> Dns
    Udp <--> Dns
    Tcp <-->|byte stream| HSock
    Udp <-->|datagrams| HSock
    Icmp <-->|ICMP Echo / ERRQUEUE| HSock
```

A user-space NAT without `root` privileges cannot open raw IP sockets (`SOCK_RAW`) on the host interface. Instead, it operates as a protocol translator between two worlds:

1. Facing the guest (`10.0.2.15`): `omvm-nat` acts as the virtual gateway (`10.0.2.2`, MAC `02:00:00:00:00:02`), parsing and constructing raw Ethernet frames, ARP replies, IPv4 headers, and TCP/UDP/ICMP packets.
2. Facing the host: `omvm-nat` opens standard non-blocking sockets (`TcpStream`, `UdpSocket`, and `SOCK_DGRAM` `IPPROTO_ICMP` ping sockets) managed by the host kernel.

For TCP, this means `omvm-sansio-netstack` implements a complete guest-facing TCP endpoint—performing the three-way handshake, tracking sequence numbers and receive windows, calculating retransmission timeouts (RTO), and running NewReno congestion control—while `omvm-nat` shuttles payload bytes to and from a host `TcpStream`.

## 7.2 Packet Parsing and Wide Internet Checksums (`wire.rs`)

`crates/omvm-sansio-netstack/src/wire.rs` handles Ethernet framing, ARP (`wire/arp.rs`), IPv4 fragmentation and reassembly (`wire/fragment.rs`), and transport headers (`wire/transport.rs`).

Because IPv4, TCP, UDP, and ICMP all verify and compute 16-bit ones' complement checksums on every packet, `wire.rs` optimizes `checksum` and `add_words` to process 4-byte chunks in native byte order inside a 64-bit accumulator:

```rust
// crates/omvm-sansio-netstack/src/wire.rs
pub fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0;
    add_words(&mut sum, data);
    !fold(sum)
}

fn add_words(sum: &mut u32, data: &[u8]) {
    let (words, tail) = data.as_chunks::<4>();
    // Defer byte swapping until after summing; IPv4 packets fit in the wide accumulator.
    let wide: u64 = words
        .iter()
        .map(|&word| u64::from(u32::from_ne_bytes(word)))
        .sum();
    let partial = u32::from(wide as u16) + u32::from((wide >> 16) as u16) + (wide >> 32) as u32;
    *sum += u32::from(fold(partial).to_be());
    let (pairs, remainder) = tail.as_chunks::<2>();
    for &pair in pairs {
        *sum += u32::from(u16::from_be_bytes(pair));
    }
    if let Some(&last) = remainder.first() {
        *sum += u32::from(last) << 8;
    }
}

fn fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}
```

By the properties of ones' complement arithmetic (RFC 1071), summing 32-bit words in native endianness into a 64-bit integer (`wide`), folding the carries down to 16 bits, and byte-swapping (`to_be()`) once at the end produces the exact same result as swapping every 16-bit word individually, while letting the compiler auto-vectorize the loop with SIMD instructions across 64 KiB jumbo frames.

In `wire/arp.rs`, the gateway answers ARP requests not only for `10.0.2.2`, but for any IPv4 address other than the guest's own `10.0.2.15` (Proxy ARP). If the host machine happens to sit on a physical LAN whose subnet overlaps the NAT subnet, the guest can still reach other hosts on that subnet through the gateway.

## 7.3 The Event Loop and Output Coalescing (`poll.rs`, `output.rs`)

`omvm __nat` runs a single-threaded `poll(2)` event loop in `crates/omvm-nat/src/poll.rs`:

```rust
// crates/omvm-nat/src/poll.rs
            let now = Instant::now();
            // Consume host readiness before reading guest frames, which can create or replace flows.
            self.host_events(&events, &fds[2..], &mut packet, now);
            self.out.flush_ack();
            if fds[1].revents & libc::POLLIN != 0 {
                self.receive_frames(&mut packet, now)?;
            }
```

### 1. Backpressure and macOS Exponential Backoff

When the guest NIC's Unix datagram socket fills up during a heavy download, `Output` (`output.rs`) queues unsent frames in `pending: VecDeque<Vec<u8>>` (up to `FRAME_BACKLOG = 32`) so frames are never reordered.

While `self.out.backlogged()` is true, `host_interests` stops polling host TCP and UDP sockets for `POLLIN`. Leaving incoming data inside the host kernel's socket buffers applies natural backpressure to remote senders without consuming user-space memory.

On Linux, `poll(2)` reports `POLLOUT` on the Unix datagram socket as soon as the guest drains its receive queue. On macOS, however, `POLLOUT` on a Unix datagram socket does not reflect the peer's receive buffer (it returns ready immediately while `send` fails with `ENOBUFS`). On macOS, `poll.rs` therefore uses a retry timer starting at `MACOS_FRAME_RETRY` (50 µs) and doubling up to 10 ms whenever the guest has not drained a frame.

### 2. Coalescing Advancing TCP ACKs (`Output::batch_ack`)

When the guest uploads data at high speed, `receive_frames` reads up to `BATCH = 32` frames per poll cycle. Sending a separate empty ACK frame back to the guest for every single data segment would double the datagram traffic across `libkrun`.

`Output::batch_ack` in `output.rs` holds up to one pure, strictly advancing ACK in `self.deferred`:

```rust
// crates/omvm-nat/src/output.rs
    pub(super) fn batch_ack(&mut self, flow: Flow, reply: Reply<'_>, data: bool) {
        if data && reply.flags == ACK && reply.payload.is_empty() {
            // Only collapse strictly advancing ACKs; duplicate ACKs carry loss information.
            if !self.deferred.as_ref().is_some_and(|(prev_flow, prev)| {
                *prev_flow == flow && prev.seq == reply.seq && tcp::seq_after(reply.ack, prev.ack)
            }) {
                self.flush_ack();
            }
            self.deferred = Some((
                flow,
                Reply {
                    payload: &[],
                    ..reply
                },
            ));
        } else {
            self.flush_ack();
            self.tcp(flow, reply);
        }
    }
```

As consecutive segments of the same flow advance `reply.ack`, each new ACK replaces `self.deferred`, collapsing up to a batch of ACKs into one frame flushed at the end of `receive_frames` (or piggybacked onto an outgoing data segment). Crucially, duplicate ACKs (`reply.ack == prev.ack`) do not satisfy `tcp::seq_after(reply.ack, prev.ack)` and are flushed immediately so the guest's fast-retransmit logic is never delayed.

## 7.4 The User-Space TCP Implementation (`tcp.rs`, `tcp/*`)

`crates/omvm-sansio-netstack/src/tcp.rs` and its submodules manage TCP state, NewReno congestion control and retransmission timers. `omvm-nat` generates initial sequence numbers and supplies segments, host bytes and the current time.

`Tcp::drive` in `omvm-nat` handles one event at a time: connection startup, a guest segment, or a host poll result (including timer expiry). Before processing the next event or removing the flow, it calls `poll_transmit()` until it returns `None`. This preserves the final ACK or reset on close. The endpoint queues headers in send order and borrows data from the retransmission queue, so it needs no second copy of the payload.

### 1. Outbound and Inbound Connection Setup

- Outbound connections (`Tcp::outbound`):
  When the guest sends a `SYN`, `omvm-nat` initiates a non-blocking `connect(2)` on a host `TcpStream` and enters `Phase::AwaitHost` without replying to the guest yet. Only when the host socket becomes writable (`POLLOUT`) does `omvm-nat` send `SYN | ACK` to the guest (`Phase::AckWait`). If the host connection fails with `ECONNREFUSED`, `omvm-nat` sends an `RST`; if it fails with `ENETUNREACH` or `EHOSTUNREACH` (or a queued Linux ICMP error), `omvm-nat` returns the corresponding ICMP Destination Unreachable packet to the guest.
  In accordance with RFC 5382 REQ-1, outbound TCP connections originating from the same guest port share the same host local port via `SO_REUSEADDR` / `SO_REUSEPORT` (`tcp_port` in `tcp/flows.rs`).
- Inbound forwarded connections (`Tcp::inbound`):
  When a host client connects to a `-p HOST:GUEST` listener, `accept_tcp` allocates an ephemeral port on `10.0.2.2`, sends a `SYN` to the guest (`Phase::SynSent`), and completes the handshake once the guest responds with `SYN | ACK`.

### 2. Window Management, SWS Avoidance, and Out-of-Order Buffering (`tcp/receive.rs`)

To sustain multi-gigabit speeds with 65520-byte jumbo frames, `omvm-nat` advertises a 1 MiB receive buffer (`MAX_RECV_BUFFER`, using `WINDOW_SCALE = 4`).

```rust
// crates/omvm-sansio-netstack/src/tcp/receive.rs
    /// Receiver SWS avoidance (RFC 9293 section 3.8.6.2.2): open the window only by at
    /// least a segment or half the buffer, and never move its right edge left.
    pub(super) fn window_to_offer(&self) -> usize {
        let offered = self.receive_window();
        let room = self.rx_room();
        if room >= offered + (self.rx_capacity() / 2).min(receive_mss(self.mtu)) {
            room
        } else {
            offered
        }
    }
```

`window_to_offer` implements Receiver Silly Window Syndrome (SWS) avoidance: after the receive buffer fills, it waits until at least one full MSS (~64 KiB) or half the buffer has been drained to the host socket before advancing the advertised window edge (`rcv_adv`), preventing tiny window updates from fragmenting the stream.

If a segment arrives out of order (`seq_after(seq, self.rcv_nxt)`), `buffer_ahead` stores one contiguous run beyond the gap in `self.ahead`. As soon as the missing in-order segment arrives, `self.ahead` is spliced directly into `self.rx` and acknowledged in a single step.

### 3. Retransmission Timeouts and NewReno Congestion Control (`tcp/recovery.rs`)

Unacknowledged segments sent to the guest are tracked in `flights: VecDeque<Flight>`:

- `Rto`: Computes smoothed RTT (`srtt`) and variance (`rttvar`) from non-retransmitted segments (Karn's algorithm), clamping RTO between `MIN_RTO` (200 ms) and `MAX_RTO` (60 s) with exponential backoff on timeouts. When the guest advertises a zero window, a persist timer probes the window periodically.
- `Congestion`: Implements slow start, congestion avoidance, fast retransmit on 3 duplicate ACKs, and RFC 6582 NewReno fast recovery (where a partial ACK during recovery immediately retransmits the next unacknowledged segment in `flights`).

## 7.5 UDP, Unprivileged ICMP Echo, and Linux Error Queues (`udp.rs`, `icmp.rs`)

### 1. UDP Mapping and Filtering (`udp.rs`)

Each active guest UDP source port is backed by one unbound host `UdpSocket` (`Udp`):

- Endpoint-Independent Mapping (RFC 4787 REQ-1): Datagrams sent from the same guest port to different external hosts share the same host socket and source port.
- Address and Port-Dependent Filtering (RFC 4787 REQ-8): The host socket forwards incoming datagrams to the guest only if the remote `SocketAddrV4` is in `peers` (endpoints the guest port has sent to within `UDP_IDLE = 300s`). When the UDP table or `peers` map reaches `MAX_FLOWS` (1024), the entry with the oldest expiration timestamp is evicted to make room.
- Preserving TTL and DF (`sys::set_path`): Before sending each datagram, `sys::set_path` applies `packet.ttl - 1` (`IP_TTL`) and `packet.df` (`IP_MTU_DISCOVER` on Linux, `IP_DONTFRAG` on macOS) to the host socket so `traceroute` and Path MTU Discovery work transparently from inside the guest.

### 2. Unprivileged ICMP Echo Sockets (`icmp/ping.rs`)

Both Linux and macOS support unprivileged ICMP Echo sockets via `socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP)`:

```rust
// crates/omvm-nat/src/icmp/ping.rs
        // macOS includes the IPv4 header and can deliver other ICMP messages.
        let start = if cfg!(target_os = "macos") {
            usize::from(buf[0] & 0x0f) * 4
        } else {
            0
        };
        let Some(message) = buf.get_mut(start..n) else {
            return Ok(None);
        };
        if message.len() < 8
            || message[0] != 0
            || message[1] != 0
            || (cfg!(target_os = "macos") && message[4..6] != guest_id.to_be_bytes())
        {
            return Ok(None);
        };
        message[4..6].copy_from_slice(&guest_id.to_be_bytes());
        message[2..4].fill(0);
        let checksum = crate::wire::checksum(message);
        message[2..4].copy_from_slice(&checksum.to_be_bytes());
```

On Linux, `recvfrom` returns only the ICMP payload for that socket's identifier. On macOS, `recvfrom` prepends the outer IPv4 header and may deliver unrelated ICMP packets; `Ping::receive` strips the IPv4 header (`start`), verifies that the ICMP Echo Reply identifier matches `guest_id`, restores the guest identifier, and recomputes the ICMP checksum.

### 3. Forwarding Host ICMP Errors via `IP_RECVERR` (`icmp/host_error.rs`)

On Linux, enabling `setsockopt(fd, IPPROTO_IP, IP_RECVERR, 1)` causes the kernel to queue asynchronous ICMP errors received from the network (such as Time Exceeded from an intermediate router or Fragmentation Needed) onto the socket's error queue (`MSG_ERRQUEUE`).

When `poll` reports `POLLERR` on a UDP, Ping, or connecting TCP socket, `host_error::drain` calls `recvmsg(fd, &mut message, MSG_ERRQUEUE | MSG_DONTWAIT)`, extracts the offending router's IP address (`SO_EE_OFFENDER`) and ICMP Type/Code/MTU from the `sock_extended_err` control message, rewrites the quoted transport header with the guest's source port or ping ID, and sends a full ICMP error packet back to the guest. On macOS (which lacks `IP_RECVERR`), if a send with `DF` set fails synchronously with `EMSGSIZE`, `send_failed` queries the outgoing interface's MTU via `getifaddrs` (`sys::interface_mtu`) and synthesizes an ICMP Fragmentation Needed (Type 3, Code 4) reply.

## 7.6 The Gateway DNS Resolver (`dns.rs`, `dns/*`)

The virtual gateway (`10.0.2.2:53`) serves DNS over both UDP and TCP in three stages:

1. Local names (`dns/hosts.rs`):
   `host.omvm.internal` resolves to the gateway address. Queries for `A` or `AAAA` records matching entries in the host's `/etc/hosts` are answered immediately (reloading `/etc/hosts` only when its `dev`, `ino`, or `mtime` changes).
2. In-memory TTL cache for UDP (`crates/omvm-sansio-netstack/src/dns/cache.rs`):
   Responses from upstream resolvers are cached until their minimum record TTL expires (including CNAME chains and negative NODATA/NXDOMAIN responses with SOA records). Subsequent queries are answered in ~33 µs with decremented TTLs.
3. Upstream resolution and macOS `mDNSResponder` integration (`dns/system.rs`):
   On Linux, queries are forwarded to the nameservers listed in the host's `/etc/resolv.conf`.
   On macOS, reading `/etc/resolv.conf` is insufficient because VPN clients and split-DNS configurations (`/etc/resolver/*`) register per-domain resolvers directly with the macOS system daemon `mDNSResponder`. `dns/system.rs` bridges this by calling `DNSServiceQueryRecord` from `<dns_sd.h>` (in `libSystem`) on a local loopback server thread, ensuring guest DNS lookups honor the exact same VPN and per-domain routing rules as native macOS applications.
