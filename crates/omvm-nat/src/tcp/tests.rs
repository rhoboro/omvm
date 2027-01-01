use super::*;
use crate::tests::{segment, wait_queued, wait_readable};
use omvm_sansio_netstack::tcp::{FIN, Reply, TIME_WAIT, URG};
use socket::prepare_stream;
use std::collections::VecDeque;
use std::{
    io::{Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    os::unix::net::UnixStream,
};

impl Tcp {
    fn guest(
        &mut self,
        segment: Segment<'_>,
        now: Instant,
        capture: impl FnMut(Reply<'_>),
    ) -> bool {
        let open = self.input(segment, now).is_ok();
        self.capture_output(capture);
        open
    }

    fn host_event(
        &mut self,
        ready: libc::c_short,
        buf: &mut [u8],
        now: Instant,
        capture: impl FnMut(Reply<'_>),
    ) -> bool {
        let open = self.poll(ready, buf, now).is_ok();
        self.capture_output(capture);
        open
    }

    fn capture_output(&mut self, mut capture: impl FnMut(Reply<'_>)) {
        while let Some(reply) = self.endpoint.poll_transmit() {
            capture(reply);
        }
    }
}

fn established_pair() -> (Tcp, TcpStream) {
    let (host, peer) = UnixStream::pair().unwrap();
    let stream = TcpStream::from(OwnedFd::from(host));
    let peer = TcpStream::from(OwnedFd::from(peer));
    (established(stream), peer)
}

fn established(stream: TcpStream) -> Tcp {
    stream.set_nonblocking(true).unwrap();
    let mut endpoint = Endpoint::passive(segment(99, 0, SYN, &[]), Seq(9), 1500);
    endpoint.connected();
    let mut tcp = Tcp::new(Upstream::Host(HostSocket::connected(stream)), endpoint);
    let now = Instant::now();
    assert!(tcp.host_event(0, &mut [], now, |_| {}));
    assert!(tcp.guest(segment(100, 10, ACK, &[]), now, |_| {}));
    tcp
}

fn capture(replies: &mut Vec<(u32, u32, u8, Vec<u8>)>) -> impl FnMut(Reply<'_>) + '_ {
    move |reply| {
        replies.push((
            reply.seq.0,
            reply.ack.0,
            reply.flags,
            reply.payload.to_vec(),
        ));
    }
}

#[test]
fn only_a_newer_syn_reopens_time_wait_with_a_higher_isn() {
    let tcp = closed_by_both(Instant::now());
    assert!(!tcp.endpoint.accepts_reopen(tcp.endpoint.next_receive()));
    assert!(tcp.endpoint.accepts_reopen(tcp.endpoint.next_receive() + 1));
    assert_eq!(tcp.endpoint.reopen_isn(Seq(11)), Seq(12));
    assert_eq!(tcp.endpoint.reopen_isn(Seq(20)), Seq(20));
}

#[test]
fn syn_ack_payload_and_fin_are_accepted_after_final_ack() {
    let (mut peer, stream) = loopback_pair();
    let now = Instant::now();
    let mut tcp = Tcp::inbound(stream, Seq(10), 1500).unwrap();
    let mut replies = Vec::new();
    tcp.host_event(0, &mut [], now, capture(&mut replies));
    replies.clear();

    assert!(tcp.guest(
        Segment {
            mss: Some(1200),
            ..segment(40, 11, SYN | ACK | FIN | PSH, b"x")
        },
        now,
        capture(&mut replies),
    ));
    let mut received = [0; 1];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"x");
    assert_eq!(
        replies,
        [(11, 41, ACK, Vec::new()), (11, 43, ACK, Vec::new())]
    );
    assert_eq!(tcp.endpoint.next_receive(), Seq(43));
}

#[test]
fn guest_payload_gets_one_ack_after_the_host_write() {
    let (mut tcp, mut peer) = established_pair();
    let segment = segment(100, 10, ACK | PSH, b"hello");
    let mut replies = Vec::new();
    let now = Instant::now();
    assert!(tcp.guest(segment, now, capture(&mut replies)));
    assert_eq!(replies, [(10, 105, ACK, Vec::new())]);
    let mut bytes = [0; 5];
    peer.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"hello");
    replies.clear();
    assert!(tcp.guest(segment, now, capture(&mut replies)));
    assert_eq!(replies, [(10, 105, ACK, Vec::new())]);
}

#[test]
fn passive_close_ends_without_time_wait() {
    let (mut tcp, peer) = established_pair();
    let now = Instant::now();
    assert!(tcp.guest(segment(100, 10, ACK | FIN, &[]), now, |_| {}));
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    let mut replies = Vec::new();
    assert!(tcp.host_event(libc::POLLIN, &mut [0; 8192], now, capture(&mut replies)));
    assert_eq!(replies, [(10, 101, FIN | ACK, vec![])]);
    assert!(!tcp.guest(segment(101, 11, ACK, &[]), now, |_| {}));
    assert!(!tcp.endpoint.is_time_wait());
}

fn loopback_pair() -> (TcpStream, TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (peer, listener.accept().unwrap().0)
}

fn established_tcp_pair() -> (Tcp, TcpStream) {
    let (peer, stream) = loopback_pair();
    prepare_stream(stream.as_fd()).unwrap();
    (established(stream), peer)
}

#[test]
fn guest_urgent_data_reaches_the_host_out_of_band() {
    let (mut tcp, peer) = established_tcp_pair();
    let urgent = Segment {
        urgent: 2,
        ..segment(100, 10, ACK | URG, b"abc")
    };
    assert!(tcp.guest(urgent, Instant::now(), |_| {}));
    let mut byte = [0; 1];
    // macOS delivers loopback packets asynchronously.
    let deadline = Instant::now() + Duration::from_secs(1);
    let oob = loop {
        // SAFETY: recv writes at most one byte.
        let oob =
            unsafe { libc::recv(peer.as_raw_fd(), byte.as_mut_ptr().cast(), 1, libc::MSG_OOB) };
        if oob == 1 || Instant::now() >= deadline {
            break oob;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!((oob, &byte), (1, b"b"));
    let mut inline = [0; 2];
    (&peer).read_exact(&mut inline).unwrap();
    assert_eq!(&inline, b"ac");
}

#[test]
fn host_urgent_data_sets_the_urgent_pointer() {
    let (mut tcp, peer) = established_tcp_pair();
    (&peer).write_all(b"xy").unwrap();
    // SAFETY: send reads one byte.
    let sent = unsafe { libc::send(peer.as_raw_fd(), b"z".as_ptr().cast(), 1, libc::MSG_OOB) };
    assert_eq!(sent, 1);
    wait_queued(tcp.host_fd().unwrap(), 3);
    // macOS does not report urgent data as POLLPRI.
    let mut fd = libc::pollfd {
        fd: tcp.host_fd().unwrap().as_raw_fd(),
        events: libc::POLLPRI,
        revents: 0,
    };
    // SAFETY: poll reads and writes the one live entry.
    unsafe { libc::poll(&mut fd, 1, 0) };
    let mut segments = Vec::new();
    assert!(tcp.host_event(
        fd.revents | libc::POLLIN,
        &mut [0; 8192],
        Instant::now(),
        |reply| {
            segments.push((
                reply.seq.0,
                reply.flags & URG != 0,
                reply.urgent,
                reply.payload.to_vec(),
            ));
        }
    ));
    let data: Vec<u8> = segments.iter().flat_map(|s| s.3.clone()).collect();
    assert_eq!(data, b"xyz");
    assert!(
        segments
            .iter()
            .all(|&(seq, urg, pointer, _)| urg && seq + u32::from(pointer) == 13)
    );
}

fn dns_segment(seq: u32, payload: &[u8]) -> Segment<'_> {
    segment(seq, 10, ACK | PSH, payload)
}

const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);

fn dns_connection(targets: Vec<SocketAddr>, now: Instant) -> Tcp {
    let syn = segment(99, 0, SYN, &[]);
    let mut tcp = Tcp::outbound_dns(targets, GATEWAY, syn, Seq(9), 1500, now);
    let mut replies = Vec::new();
    assert!(tcp.host_event(0, &mut [], now, capture(&mut replies)));
    assert_eq!(replies[0].2, SYN | ACK);
    assert!(tcp.guest(dns_segment(100, &[]), now, |_| {}));
    tcp
}

const LOCALHOST_QUERY: &[u8] =
    b"\x00\x1b\x00\x01\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x09localhost\x00\x00\x01\x00\x01";

#[test]
fn dns_hosts_without_upstream() {
    let now = Instant::now();
    let mut tcp = dns_connection(vec![], now);
    let query = LOCALHOST_QUERY;
    let mut replies = Vec::new();
    assert!(tcp.guest(dns_segment(100, query), now, capture(&mut replies)));
    let response = &replies.iter().find(|r| !r.3.is_empty()).unwrap().3;
    assert_eq!(
        usize::from(u16::from_be_bytes([response[0], response[1]])),
        response.len() - 2
    );
    assert_eq!(&response[2..8], b"\x00\x01\x81\x80\x00\x01");
    assert_ne!(&response[8..10], &[0, 0]);
    assert_eq!(&response[14..query.len()], &query[14..]);
    assert!(tcp.host_fd().is_none());
    let fin = segment(100 + query.len() as u32, 10, FIN | ACK, &[]);
    assert!(tcp.guest(fin, now, capture(&mut replies)));
    assert!(replies.iter().any(|r| r.2 & FIN != 0));
}

#[test]
fn unread_dns_answers_are_bounded() {
    let now = Instant::now();
    let mut tcp = dns_connection(vec![], now);
    let queries = LOCALHOST_QUERY.repeat(40);
    let mut seq = 100;
    let mut replies = Vec::new();
    while tcp.guest(dns_segment(seq, &queries), now, capture(&mut replies)) {
        assert!(tcp.endpoint.framed_buffers().1.len() < 2 * MAX_BUFFER);
        seq += queries.len() as u32;
        replies.clear();
    }

    assert!(tcp.endpoint.framed_buffers().1.len() >= MAX_BUFFER);
    assert_ne!(replies.last().unwrap().2 & RST, 0);
}

fn dns_localhost_pair() -> (Tcp, TcpStream) {
    let (stream, peer) = loopback_pair();
    peer.set_nonblocking(true).unwrap();
    stream.set_nonblocking(true).unwrap();
    let mut tcp = dns_connection(vec![], Instant::now());
    let Upstream::Dns { resolver, .. } = &mut tcp.upstream else {
        unreachable!()
    };
    *resolver = Some(HostSocket::connected(stream));
    (tcp, peer)
}

fn dns_query_frame() -> Vec<u8> {
    let query = [0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, b'a', 0, 0, 1, 0, 1];
    let mut frame = vec![0, query.len() as u8];
    frame.extend_from_slice(&query);
    frame
}

#[test]
fn dns_connect_timeout_switches_resolver() {
    let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let targets = vec![first.local_addr().unwrap(), second.local_addr().unwrap()];
    let now = Instant::now();
    let mut tcp = dns_connection(targets, now);
    let frame = dns_query_frame();
    assert!(tcp.guest(dns_segment(100, &frame[..1]), now, |_| {}));
    assert!(tcp.host_fd().is_none());
    assert!(tcp.guest(dns_segment(101, &frame[1..]), now, |_| {}));
    assert_eq!(tcp.deadline(), Some(now + DNS_CONNECT_TIMEOUT));
    assert_eq!(tcp.events(), libc::POLLOUT);
    assert!(tcp.host_event(0, &mut [], now + DNS_CONNECT_TIMEOUT, |_| {}));
    assert_eq!(tcp.deadline(), Some(now + 2 * DNS_CONNECT_TIMEOUT));
    let mut fd = libc::pollfd {
        fd: tcp.host_fd().unwrap().as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: poll reads and writes the one live entry.
    assert_eq!(unsafe { libc::poll(&mut fd, 1, 1000) }, 1);
    assert_eq!(
        tcp.upstream.host().unwrap().stream.peer_addr().unwrap(),
        second.local_addr().unwrap()
    );
    let mut replies = Vec::new();
    assert!(tcp.host_event(
        fd.revents,
        &mut [0; 8192],
        now + DNS_CONNECT_TIMEOUT,
        capture(&mut replies)
    ));
    assert!(replies.iter().all(|r| r.2 == ACK));
    assert_eq!(tcp.deadline(), Some(now + DnsTcp::IDLE_TIMEOUT));
    let (mut peer, _) = second.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut received = vec![0; frame.len()];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(received, frame);
}

#[test]
fn dns_frames_allow_split_prefix_and_out_of_order_responses() {
    let mut dns = DnsTcp::new(Vec::new(), GATEWAY, Instant::now());
    let first = dns_query_frame();
    let mut second = first.clone();
    second[3] = 2; // A second DNS transaction ID on the same stream.
    let queries = [&first[..], &second].concat();
    let mut upstream = VecDeque::new();
    assert!(dns.receive_requests(&queries[..1], &mut upstream, &mut VecDeque::new()));
    assert!(upstream.is_empty());
    assert!(dns.receive_requests(&queries[1..], &mut upstream, &mut VecDeque::new()));
    assert_eq!(upstream.make_contiguous(), queries);

    let mut responses = [second.as_slice(), &first].concat();
    responses[4] |= 0x80;
    responses[first.len() + 4] |= 0x80;
    let mut downstream = VecDeque::new();
    dns.receive_responses(&responses[..1], &mut downstream);
    assert!(downstream.is_empty());
    dns.receive_responses(&responses[1..], &mut downstream);
    assert_eq!(downstream.make_contiguous(), responses);
    assert!(dns.questions.is_empty());
}

#[test]
fn dns_gate_forwards_segmented_complete_query_only() {
    let (mut tcp, mut peer) = dns_localhost_pair();
    let frame = dns_query_frame();
    let now = Instant::now();
    let split = 7;
    assert!(tcp.guest(dns_segment(100, &frame[..split]), now, |_| {},));
    let mut received = [0; 64];
    assert_eq!(
        peer.read(&mut received).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(tcp.guest(
        dns_segment(100 + split as u32, &frame[split..]),
        now,
        |_| {},
    ));
    wait_queued(peer.as_fd(), frame.len());
    peer.read_exact(&mut received[..frame.len()]).unwrap();
    assert_eq!(&received[..frame.len()], &frame);
}

#[test]
fn dns_localhost_returns_only_a_matching_validated_response() {
    let (mut tcp, mut peer) = dns_localhost_pair();
    let frame = dns_query_frame();
    let now = Instant::now();
    assert!(tcp.guest(dns_segment(100, &frame), now, |_| {}));
    wait_queued(peer.as_fd(), frame.len());
    let mut query_wire = vec![0; frame.len()];
    peer.read_exact(&mut query_wire).unwrap();
    assert_eq!(query_wire, frame);

    let mut response = frame[2..].to_vec();
    response[2] = 0x81;
    response[3] = 0x80;
    let mut response_frame = vec![0, response.len() as u8];
    response_frame.extend_from_slice(&response);
    peer.write_all(&response_frame).unwrap();
    wait_readable(tcp.host_fd().unwrap());
    let mut replies = Vec::new();
    assert!(tcp.host_event(libc::POLLIN, &mut [0; 8192], now, capture(&mut replies)));
    let bytes: Vec<u8> = replies
        .iter()
        .flat_map(|reply| reply.3.iter().copied())
        .collect();
    assert_eq!(bytes, response_frame);
    assert!(tcp.upstream.dns().unwrap().questions.is_empty());
}

#[test]
fn dns_localhost_ignores_unsolicited_frame_and_propagates_eof() {
    let (mut tcp, mut peer) = dns_localhost_pair();
    let mut response = dns_query_frame()[2..].to_vec();
    response[2] = 0x81;
    response[3] = 0x80;
    let mut frame = vec![0, response.len() as u8];
    frame.extend_from_slice(&response);
    peer.write_all(&frame).unwrap();
    wait_readable(tcp.host_fd().unwrap());
    let mut replies = Vec::new();
    assert!(tcp.host_event(
        libc::POLLIN,
        &mut [0; 8192],
        Instant::now(),
        capture(&mut replies)
    ));
    assert!(replies.iter().all(|reply| reply.3.is_empty()));
    drop(peer);
    wait_readable(tcp.host_fd().unwrap());
    assert!(tcp.host_event(
        libc::POLLIN,
        &mut [0; 8192],
        Instant::now(),
        capture(&mut replies)
    ));
    assert!(replies.iter().any(|reply| reply.2 & FIN != 0));
    assert!(replies.iter().all(|reply| reply.3.is_empty()));
}

#[test]
fn dns_gate_never_forwards_malformed_query_bytes() {
    let (mut tcp, mut peer) = dns_localhost_pair();
    let malformed = [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let now = Instant::now();
    let mut replies = Vec::new();
    assert!(!tcp.guest(dns_segment(100, &malformed), now, capture(&mut replies),));
    assert!(replies.iter().any(|reply| reply.2 & RST != 0));
    let mut received = [0; 32];
    assert_eq!(
        peer.read(&mut received).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn full_transmit_queue_pauses_host_poll_until_guest_makes_room() {
    let (mut tcp, _peer) = established_pair();
    tcp.endpoint.transmit(&vec![0; MAX_BUFFER]);
    assert_eq!(tcp.events(), 0);
    assert!(tcp.guest(segment(100, 10, ACK, &[]), Instant::now(), |_| {}));
    assert_ne!(tcp.events() & libc::POLLIN, 0);
}

#[test]
fn half_close_preserves_guest_writes_and_time_wait() {
    let (mut tcp, mut peer) = established_pair();
    let now = Instant::now();
    let mut replies = Vec::new();
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(tcp.host_event(libc::POLLIN, &mut [0; 8192], now, capture(&mut replies)));
    assert_eq!(replies.iter().filter(|reply| reply.2 & FIN != 0).count(), 1);
    let guest_fin = Segment {
        window: u16::MAX,
        ..segment(tcp.endpoint.next_receive().0, 11, ACK | FIN, b"x")
    };
    // The host's FIN leaves the other direction open.
    assert!(tcp.guest(guest_fin, now, capture(&mut replies)));
    assert!(tcp.endpoint.is_time_wait());
    let mut received = Vec::new();
    peer.read_to_end(&mut received).unwrap();
    assert_eq!(received, b"x");
    assert_eq!(replies.iter().filter(|reply| reply.2 & FIN != 0).count(), 1);
    replies.clear();
    assert!(tcp.guest(guest_fin, now, capture(&mut replies),));
    assert!(replies.iter().any(|reply| reply.2 & ACK != 0));
    assert!(!tcp.host_event(0, &mut [], now + TIME_WAIT, |_| {}));
}

fn closed_by_both(now: Instant) -> Tcp {
    let (mut tcp, peer) = established_pair();
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(tcp.host_event(libc::POLLIN, &mut [0; 8192], now, |_| {}));
    let fin = Segment {
        window: u16::MAX,
        ..segment(tcp.endpoint.next_receive().0, 11, ACK | FIN, &[])
    };
    assert!(tcp.guest(fin, now, |_| {}));
    assert!(tcp.endpoint.is_time_wait());
    tcp
}

#[test]
fn time_wait_table_expires_in_order_and_keeps_a_reused_flow() {
    use crate::Flow;
    use std::net::{Ipv4Addr, SocketAddrV4};
    let flow = |port| Flow {
        peer: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 80),
        guest: port,
    };
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    let mut table = TimeWait::default();
    table.insert(flow(1), closed_by_both(now));
    table.insert(flow(2), closed_by_both(now));
    assert_eq!(table.deadline(), Some(now + TIME_WAIT));
    // Port 2 closes again after reuse; its first expiry must not drop it.
    table.remove(&flow(2));
    table.insert(flow(2), closed_by_both(later));

    table.expire(now + TIME_WAIT);
    assert!(table.get_mut(&flow(1)).is_none());
    assert!(table.get_mut(&flow(2)).is_some());
    assert_eq!(table.deadline(), Some(later + TIME_WAIT));
    table.expire(later + TIME_WAIT);
    assert!(table.get_mut(&flow(2)).is_none());
    assert_eq!(table.deadline(), None);
}

#[test]
fn time_wait_reclaims_stale_deadlines_before_they_expire() {
    let flow = crate::Flow {
        peer: "192.0.2.1:80".parse().unwrap(),
        guest: 1234,
    };
    let now = Instant::now();
    let mut table = TimeWait::default();
    for _ in 0..2 * crate::MAX_FLOWS {
        table.insert(flow, closed_by_both(now));
        table.remove(&flow);
    }
    let later = now + Duration::from_secs(1);
    table.insert(flow, closed_by_both(later));
    assert_eq!(table.deadline(), Some(later + TIME_WAIT));
    table.expire(later + TIME_WAIT);
    assert!(table.get(&flow).is_none());
}

#[test]
fn time_wait_capacity_skips_stale_entries_after_reuse() {
    let flow = |guest| crate::Flow {
        peer: "192.0.2.1:80".parse().unwrap(),
        guest,
    };
    let now = Instant::now();
    let mut table = TimeWait::default();
    table.insert(flow(0), closed_by_both(now));
    table.remove(&flow(0));
    for port in 1..crate::MAX_FLOWS as u16 {
        table.insert(flow(port), closed_by_both(now));
    }

    let later = now + Duration::from_secs(1);
    table.insert(flow(0), closed_by_both(later));
    table.insert(flow(crate::MAX_FLOWS as u16), closed_by_both(later));
    assert!(table.get(&flow(0)).is_some());
    assert!(table.get(&flow(1)).is_none());
    assert!(table.get(&flow(2)).is_some());
}

#[test]
fn guest_port_unreachable_aborts_a_connection_being_opened() {
    let (_client, stream) = loopback_pair();
    let mut tcp = Tcp::inbound(stream, Seq(10), 1500).unwrap();
    assert!(tcp.host_event(0, &mut [], Instant::now(), |_| {}));
    assert_eq!(tcp.endpoint.guest_unreachable(1, Seq(10)), Ok(()));
    assert_eq!(tcp.endpoint.guest_unreachable(3, Seq(11)), Ok(()));
    assert_eq!(tcp.endpoint.guest_unreachable(3, Seq(10)), Err(Closed));
}
