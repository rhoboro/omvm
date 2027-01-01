use super::*;
use std::net::SocketAddr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use tcp::{ACK, RST, SYN, Segment, Seq};

const NET: Network = Network {
    guest: Ipv4Addr::new(10, 0, 2, 15),
    gateway: Ipv4Addr::new(10, 0, 2, 2),
    mac: [2, 0, 0, 0, 0, 15],
    mtu: 65520,
};
const REMOTE: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9);

/// Waits up to a second for `fd` to be readable: macOS delivers loopback packets
/// asynchronously.
pub(crate) fn wait_readable(fd: BorrowedFd<'_>) {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll reads and writes the one live entry.
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 1000) }, 1);
}

/// Waits up to a second until `fd` has `bytes` queued to read.
pub(crate) fn wait_queued(fd: BorrowedFd<'_>, bytes: usize) {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let mut queued: libc::c_int = 0;
        // SAFETY: FIONREAD writes one c_int.
        let result = unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &mut queued) };
        assert_eq!(result, 0);
        if queued as usize >= bytes {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{queued} of {bytes} bytes queued"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn nat(mappings: &[PortMapping]) -> (Nat, UnixDatagram) {
    let (frames, guest) = UnixDatagram::pair().unwrap();
    guest
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    (Nat::new(frames, NET, mappings, &[]).unwrap(), guest)
}

/// A guest UDP frame with this TTL and IP protocol number.
fn guest_udp(port: u16, to: SocketAddrV4, data: &[u8], ttl: u8, protocol: u8) -> Vec<u8> {
    let mut frame = Vec::new();
    wire::send_udp(
        wire::GATEWAY_MAC,
        SocketAddrV4::new(NET.guest, port),
        to,
        data,
        &mut frame,
    );
    frame[6..12].copy_from_slice(&NET.mac);
    frame[23] = protocol;
    set_ttl(&mut frame, ttl);
    frame
}

fn set_ttl(frame: &mut [u8], ttl: u8) {
    frame[22] = ttl;
    frame[24..26].fill(0);
    let sum = wire::checksum(&frame[14..34]);
    frame[24..26].copy_from_slice(&sum.to_be_bytes());
}

/// The type and code, sender and quoted datagram of the next frame, an ICMP error.
fn icmp_error(guest: &UnixDatagram) -> ([u8; 2], Ipv4Addr, Vec<u8>) {
    let mut buf = [0; 1500];
    let n = guest.recv(&mut buf).unwrap();
    let ip = &buf[14..n];
    assert_eq!(ip[9], ICMP);
    assert_eq!(wire::checksum(&ip[20..]), 0);
    let from = Ipv4Addr::from(<[u8; 4]>::try_from(&ip[12..16]).unwrap());
    ([ip[20], ip[21]], from, ip[28..].to_vec())
}

/// A UDP socket on host 127.0.0.1, published to the guest, and its address at the gateway.
fn host_udp(nat: &mut Nat) -> (UdpSocket, SocketAddrV4) {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    nat.host_udp.insert(port);
    (socket, SocketAddrV4::new(NET.gateway, port))
}

pub(crate) fn segment(seq: u32, ack: u32, flags: u8, payload: &[u8]) -> Segment<'_> {
    Segment {
        seq: Seq(seq),
        ack: Seq(ack),
        flags,
        window: 4096,
        mss: None,
        window_scale: None,
        urgent: 0,
        payload,
    }
}

/// A guest TCP SYN from guest port 5000 to `to`.
fn guest_syn(to: SocketAddrV4) -> Vec<u8> {
    let mut frame = Vec::new();
    let syn = segment(7, 0, SYN, &[]);
    wire::send_tcp(
        wire::GATEWAY_MAC,
        SocketAddrV4::new(NET.guest, 5000),
        to,
        syn,
        &mut frame,
    );
    frame[6..12].copy_from_slice(&NET.mac);
    frame
}

/// A guest ICMP echo request to `to`.
fn guest_ping(to: Ipv4Addr) -> Vec<u8> {
    let mut echo = [8, 0, 0, 0, 0, 1, 0, 1];
    let sum = wire::checksum(&echo);
    echo[2..4].copy_from_slice(&sum.to_be_bytes());
    // Replace the eight-byte UDP header with an echo request of the same size.
    let mut frame = guest_udp(5000, SocketAddrV4::new(to, 9), &[], 64, ICMP);
    frame[34..].copy_from_slice(&echo);
    frame
}

/// A non-loopback address of this host, if it has a route out.
fn host_address() -> Option<Ipv4Addr> {
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe.connect(REMOTE).ok()?;
    match probe.local_addr().ok()? {
        SocketAddr::V4(local) if external_ip(*local.ip()) => Some(*local.ip()),
        _ => None,
    }
}

#[test]
fn ordinary_udp_capacity_does_not_consume_forward_slots() {
    let (mut nat, guest) = nat(&[PortMapping {
        host: HostPort {
            number: 0,
            protocol: Protocol::Udp,
        },
        guest: 8000,
    }]);
    nat.flow_limit = 1;
    let now = Instant::now();
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    nat.udp.insert(50000, Udp::open(now).unwrap());
    let listener = nat.udp_listeners[0].socket.local_addr().unwrap();
    client.send_to(b"request", listener).unwrap();
    wait_readable(nat.udp_listeners[0].socket.as_fd());
    let mut buf = [0; 1500];
    nat.forward_udp(0, now, &mut buf);
    let n = guest.recv(&mut buf).unwrap();
    let (source, dest, payload) = wire::udp(NET.gateway, NET.guest, &buf[34..n]).unwrap();
    assert_eq!((dest, payload), (8000, b"request".as_slice()));
    let reply = guest_udp(
        dest,
        SocketAddrV4::new(NET.gateway, source),
        b"reply",
        64,
        UDP,
    );
    nat.input(&reply, now);
    let (n, sender) = client.recv_from(&mut buf).unwrap();
    assert_eq!(sender, listener);
    assert_eq!(&buf[..n], b"reply");
    assert_eq!(nat.idle_deadline, Some(now + UDP_IDLE));
    let later = now + Duration::from_secs(1);
    client.send_to(b"again", listener).unwrap();
    wait_readable(nat.udp_listeners[0].socket.as_fd());
    nat.forward_udp(0, later, &mut buf);
    let n = guest.recv(&mut buf).unwrap();
    assert_eq!(
        wire::udp(NET.gateway, NET.guest, &buf[34..n]).unwrap().0,
        source
    );
    nat.expire_idle(now + UDP_IDLE);
    assert!(nat.udp.is_empty());
    assert_eq!(nat.idle_deadline, Some(later + UDP_IDLE));
    assert_eq!(nat.udp_forwards.len(), 1);
    nat.expire_idle(later + UDP_IDLE);
    assert_eq!(nat.idle_deadline, None);
    assert_eq!(nat.udp_forwards.len(), 0);
}

#[test]
fn one_guest_udp_port_maps_to_one_host_port_open_to_the_peers_it_sent_to() {
    let (mut nat, guest) = nat(&[]);
    let now = Instant::now();
    let servers: Vec<_> = (0..3).map(|_| host_udp(&mut nat)).collect();
    let mut buf = [0; 1500];
    let mut sources = Vec::new();
    for (server, to) in &servers[..2] {
        nat.input(&guest_udp(5000, *to, b"out", 64, UDP), now);
        sources.push(server.recv_from(&mut buf).unwrap().1);
    }
    assert_eq!(sources[0], sources[1]);
    servers[2].0.send_to(b"stranger", sources[0]).unwrap();
    servers[1].0.send_to(b"in", sources[0]).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    nat.receive_udp(5000, 0, now, &mut buf);
    let n = guest.recv(&mut buf).unwrap();
    let (source, dest, payload) = wire::udp(NET.gateway, NET.guest, &buf[34..n]).unwrap();
    assert_eq!(source, servers[1].1.port());
    assert_eq!((dest, payload), (5000, b"in".as_slice()));
    guest.set_nonblocking(true).unwrap();
    assert!(guest.recv(&mut buf).is_err());
}

#[test]
fn the_gateway_rejects_unserved_ports_and_protocols_and_expiring_ttl() {
    let (mut nat, guest) = nat(&[]);
    let now = Instant::now();
    let closed = SocketAddrV4::new(NET.gateway, 9);
    for (frame, kind) in [
        (guest_udp(5000, closed, b"x", 64, UDP), [3, 3]),
        (guest_udp(5000, closed, b"x", 64, 99), [3, 2]),
        (guest_udp(5000, REMOTE, b"x", 1, UDP), [11, 0]),
        (guest_udp(5000, REMOTE, b"x", 64, 99), [3, 13]),
    ] {
        nat.input(&frame, now);
        let (got, from, quote) = icmp_error(&guest);
        assert_eq!((got, from), (kind, NET.gateway));
        assert_eq!(quote, frame[14..]);
    }
    let (_server, host) = host_udp(&mut nat);
    nat.host_tcp.insert(host.port());
    for ttl in [0, 1] {
        let mut syn = guest_syn(host);
        set_ttl(&mut syn, ttl);
        for frame in [guest_udp(5000, host, b"x", ttl, UDP), syn] {
            nat.input(&frame, now);
            let (got, from, quote) = icmp_error(&guest);
            assert_eq!((got, from), ([11, 0], NET.gateway));
            assert_eq!(quote, frame[14..]);
        }
    }
    assert!(nat.udp.is_empty());
    assert!(nat.tcp.ordinary.is_empty());
}

#[test]
fn forwarded_flows_skip_host_ports_at_the_gateway() {
    let flows = HashMap::<Flow, ()>::new();
    let port = |host_ports| {
        allocate(&mut 49152, NET.gateway, 8000, &flows, &host_ports).map(|flow| flow.peer.port())
    };
    assert_eq!(port(HashSet::new()), Some(49152));
    assert_eq!(port(HashSet::from([49152, 49153])), Some(49154));
    assert_eq!(port((49152..=u16::MAX).collect()), None);
}

#[test]
fn a_full_udp_table_replaces_the_least_recently_used_mapping() {
    let (mut nat, _guest) = nat(&[]);
    let (server, to) = host_udp(&mut nat);
    nat.flow_limit = 2;
    let now = Instant::now();
    for (i, port) in [5000, 5001, 5000, 5002].into_iter().enumerate() {
        let data = [i as u8];
        nat.input(
            &guest_udp(port, to, &data, 64, UDP),
            now + Duration::from_secs(i as u64),
        );
        let mut buf = [0; 1];
        assert_eq!(server.recv(&mut buf).unwrap(), 1);
        assert_eq!(buf, data);
    }
    assert_eq!(nat.udp.len(), 2);
    assert!(!nat.udp.contains_key(&5001));
}

#[cfg(target_os = "linux")]
#[test]
fn queued_udp_error_does_not_drop_the_next_datagram_to_another_peer() {
    let (mut nat, guest) = nat(&[]);
    let now = Instant::now();
    let (server, second) = host_udp(&mut nat);
    server.set_nonblocking(true).unwrap();
    let (closed, first) = host_udp(&mut nat);
    nat.udp.insert(5000, Udp::open(now).unwrap());
    drop(closed);

    // Two guest frames in one batch, before the poll loop handles POLLERR.
    nat.input(&guest_udp(5000, first, b"first", 64, UDP), now);
    nat.input(&guest_udp(5000, second, b"second", 64, UDP), now);
    let mut buf = [0; 64];
    let n = server.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"second");
    assert_eq!(
        server.recv(&mut buf).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let (kind, _, quote) = icmp_error(&guest);
    assert_eq!(kind, [3, 3]);
    assert_eq!(
        quote[20..24],
        [5000u16.to_be_bytes(), first.port().to_be_bytes()].concat()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn host_errors_reach_the_guest_with_its_own_ports() {
    let (mut nat, guest) = nat(&[]);
    let now = Instant::now();
    let udp = Udp::open(now).unwrap();
    let closed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let SocketAddr::V4(target) = closed.local_addr().unwrap() else {
        unreachable!()
    };
    drop(closed);
    udp.socket.send_to(b"hello", target).unwrap();
    nat.udp.insert(5000, udp);
    std::thread::sleep(Duration::from_millis(50));
    nat.receive_udp(5000, libc::POLLERR, now, &mut [0; 64]);
    let (kind, from, quote) = icmp_error(&guest);
    assert_eq!((kind, from), ([3, 3], NET.gateway));
    assert_eq!(
        quote[12..20],
        [NET.guest.octets(), NET.gateway.octets()].concat()
    );
    assert_eq!(
        quote[20..26],
        icmp::transport_header(5000, target.port(), [0, 13, 0, 0])[..6]
    );
}

#[test]
fn a_refused_host_connection_resets_the_guest() {
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let (mut nat, guest) = nat(&[]);
    nat.host_tcp.insert(port);
    let to = SocketAddrV4::new(NET.gateway, port);
    nat.input(&guest_syn(to), Instant::now());
    std::thread::sleep(Duration::from_millis(50));
    let flow = Flow {
        peer: to,
        guest: 5000,
    };
    nat.poll_tcp(
        flow,
        libc::POLLOUT | libc::POLLERR,
        &mut [0; 64],
        Instant::now(),
    );
    assert!(!nat.tcp.ordinary.contains_key(&flow));
    let mut buf = [0; 1500];
    let n = guest.recv(&mut buf).unwrap();
    let (_, _, reset) = wire::tcp(NET.gateway, NET.guest, &buf[34..n]).unwrap();
    assert_eq!((reset.flags, reset.ack), (RST | ACK, Seq(8)));
}

#[test]
fn the_host_and_the_guest_itself_are_unreachable_except_for_host_ports() {
    let (mut nat, guest) = nat(&[]);
    let now = Instant::now();
    let mut targets = vec![NET.guest];
    targets.extend(host_address());
    for ip in targets {
        let to = SocketAddrV4::new(ip, 9);
        let ping = guest_ping(ip);
        for frame in [guest_udp(5000, to, b"x", 64, UDP), guest_syn(to), ping] {
            nat.input(&frame, now);
            let (kind, from, quote) = icmp_error(&guest);
            assert_eq!((kind, from), ([3, 13], NET.gateway), "{ip}");
            assert_eq!(quote, frame[14..]);
        }
    }
    assert!(nat.udp.is_empty() && nat.tcp.ordinary.is_empty() && nat.pings.is_empty());

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let to = SocketAddrV4::new(NET.gateway, listener.local_addr().unwrap().port());
    nat.input(&guest_syn(to), now);
    let mut buf = [0; 1500];
    let n = guest.recv(&mut buf).unwrap();
    let (_, _, reset) = wire::tcp(NET.gateway, NET.guest, &buf[34..n]).unwrap();
    assert_eq!(reset.flags & RST, RST);
}
