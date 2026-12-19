use super::*;
use crate::tests::{wait_queued, wait_readable};
use socket::prepare_stream;
use std::{
    io::{Read, Write},
    os::fd::{FromRawFd, IntoRawFd},
    os::unix::net::UnixStream,
};

fn established_pair() -> (Tcp, TcpStream) {
    let (host, peer) = UnixStream::pair().unwrap();
    host.set_nonblocking(true).unwrap();
    let stream = unsafe { TcpStream::from_raw_fd(host.into_raw_fd()) };
    let mut tcp = Tcp::new(
        Some(HostSocket::connected(stream)),
        10,
        1500,
        Phase::Established,
    );
    tcp.rcv_nxt = 100;
    tcp.rcv_adv.set(100 + MAX_RECV_BUFFER as u32);
    tcp.peer_window = u16::MAX as usize;
    (tcp, unsafe { TcpStream::from_raw_fd(peer.into_raw_fd()) })
}

fn capture(replies: &mut Vec<(u32, u32, u8, Vec<u8>)>) -> impl FnMut(Reply<'_>) + '_ {
    move |reply| {
        replies.push((reply.seq, reply.ack, reply.flags, reply.payload.to_vec()));
    }
}

#[test]
fn sequence_comparison_wraps() {
    assert!(seq_after(1, u32::MAX));
    assert!(!seq_after(u32::MAX, 1));
}

#[test]
fn mss_is_limited_by_mtu_and_offer() {
    assert_eq!(segment_mss(1500, Some(1200)), 1200);
    assert_eq!(segment_mss(576, Some(1460)), 536);
    assert_eq!(segment_mss(1500, None), 536);
}

#[test]
fn only_a_newer_syn_reopens_time_wait_with_a_higher_isn() {
    let tcp = closed_by_both(Instant::now());
    assert!(!tcp.accepts_reopen(tcp.rcv_nxt));
    assert!(tcp.accepts_reopen(tcp.rcv_nxt + 1));
    assert_eq!(tcp.reopen_isn(tcp.snd_nxt), tcp.snd_nxt + 1);
    assert_eq!(tcp.reopen_isn(tcp.snd_nxt + 9), tcp.snd_nxt + 9);
}

#[test]
fn syn_windows_are_unscaled_and_negotiated_shifts_are_independent() {
    let (mut tcp, _peer) = established_pair();
    tcp.phase = Phase::SynSent;
    let now = Instant::now();
    tcp.poll(0, &mut [], now, |reply| {
        assert_eq!(reply.flags, SYN);
        assert_eq!(reply.window_scale, Some(WINDOW_SCALE));
        assert_eq!(reply.window, u16::MAX);
    });
    let syn_ack = Segment {
        seq: 40,
        ack: 11,
        flags: SYN | ACK,
        window: 4096,
        mss: None,
        window_scale: Some(7),
        urgent: 0,
        payload: &[],
    };
    assert!(tcp.input(syn_ack, now, |reply| {
        assert_eq!(reply.flags, ACK);
        assert_eq!(reply.window_scale, None);
        assert_eq!(reply.window, u16::MAX);
    }));
    assert_eq!(tcp.peer_window, 4096);
    // A forwarded server may retry if the final handshake ACK was lost.
    let mut replies = Vec::new();
    assert!(tcp.input(syn_ack, now, capture(&mut replies)));
    assert_eq!(replies, [(11, 41, ACK, vec![])]);
    let ack = Segment {
        seq: 41,
        flags: ACK,
        window_scale: None,
        urgent: 0,
        ..syn_ack
    };
    assert!(tcp.input(ack, now, |_| {}));
    assert_eq!(tcp.peer_window, 4096 << 7);
    assert_eq!(scale_window(4096, None), 4096);
}

#[test]
fn syn_ack_payload_and_fin_are_accepted_after_final_ack() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let now = Instant::now();
    let mut tcp = Tcp::inbound(stream, 10, 1500).unwrap();
    let mut replies = Vec::new();
    tcp.poll(0, &mut [], now, capture(&mut replies));
    replies.clear();

    assert!(tcp.input(
        Segment {
            seq: 40,
            ack: 11,
            flags: SYN | ACK | FIN | PSH,
            window: 4096,
            mss: Some(1200),
            window_scale: None,
            urgent: 0,
            payload: b"x",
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
    assert_eq!(tcp.rcv_nxt, 43);
}

#[test]
fn guest_payload_gets_one_ack_after_the_host_write() {
    let (mut tcp, mut peer) = established_pair();
    let segment = Segment {
        seq: 100,
        ack: 10,
        flags: ACK | PSH,
        window: 4096,
        mss: None,
        window_scale: None,
        urgent: 0,
        payload: b"hello",
    };
    let mut replies = Vec::new();
    let now = Instant::now();
    assert!(tcp.input(segment, now, capture(&mut replies)));
    assert_eq!(replies, [(10, 105, ACK, Vec::new())]);
    let mut bytes = [0; 5];
    peer.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"hello");
    replies.clear();
    assert!(tcp.input(segment, now, capture(&mut replies)));
    assert_eq!(replies, [(10, 105, ACK, Vec::new())]);
}

#[test]
fn filling_a_gap_acknowledges_buffered_bytes_once_across_wrap() {
    let (mut tcp, mut peer) = established_pair();
    tcp.rcv_nxt = u32::MAX - 1;
    tcp.rcv_adv.set(6);
    let now = Instant::now();
    for (seq, data, ack) in [
        (0, b"cd".as_slice(), u32::MAX - 1),
        (2, b"ef", u32::MAX - 1),
        (u32::MAX - 1, b"abc", 4),
    ] {
        let mut replies = Vec::new();
        assert!(tcp.input(segment(seq, 10, ACK, data), now, capture(&mut replies)));
        assert_eq!(replies, [(10, ack, ACK, vec![])]);
    }
    let mut bytes = [0; 6];
    peer.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"abcdef");
}

#[test]
fn partially_overlapping_retransmission_only_appends_new_suffix() {
    let (mut tcp, mut peer) = established_pair();
    // "a" reached the host; "bc" is acknowledged but still buffered.
    tcp.rx.extend(b"bc");
    tcp.rcv_nxt = 103;
    let mut replies = Vec::new();
    assert!(tcp.input(
        Segment {
            seq: 100,
            ack: 10,
            flags: ACK | PSH,
            window: 4096,
            mss: None,
            window_scale: None,
            urgent: 0,
            payload: b"abcde",
        },
        Instant::now(),
        capture(&mut replies),
    ));
    let mut received = [0; 4];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"bcde");
    assert_eq!(tcp.rcv_nxt, 105);
}

fn segment(seq: u32, ack: u32, flags: u8, payload: &[u8]) -> Segment<'_> {
    Segment {
        seq,
        ack,
        flags,
        window: 4096,
        mss: None,
        window_scale: None,
        urgent: 0,
        payload,
    }
}

#[test]
fn unacceptable_segments_are_acknowledged_and_dropped() {
    let (mut tcp, _peer) = established_pair();
    let now = Instant::now();
    let mut replies = Vec::new();
    let beyond = 100 + MAX_RECV_BUFFER as u32;
    assert!(tcp.input(segment(beyond, 10, ACK, b"x"), now, capture(&mut replies)));
    // ACKs for data not yet sent are rejected too.
    assert!(tcp.input(segment(100, 11, ACK, b"x"), now, capture(&mut replies)));
    // A segment without ACK carries no data.
    assert!(tcp.input(segment(100, 0, PSH, b"x"), now, capture(&mut replies)));
    assert_eq!(replies, [(10, 100, ACK, vec![]), (10, 100, ACK, vec![])]);
    assert_eq!(tcp.rcv_nxt, 100);
    assert!(tcp.rx.is_empty());
}

#[test]
fn rst_closes_only_at_the_expected_sequence_and_syn_gets_a_challenge_ack() {
    let (mut tcp, _peer) = established_pair();
    let now = Instant::now();
    let mut replies = Vec::new();
    assert!(tcp.input(segment(99, 0, RST, &[]), now, capture(&mut replies)));
    assert!(replies.is_empty());
    assert!(tcp.input(segment(101, 0, RST, &[]), now, capture(&mut replies)));
    // A new connection on the same ports while the NAT still holds the old one.
    assert!(tcp.input(segment(5000, 0, SYN, &[]), now, capture(&mut replies)));
    assert_eq!(replies, [(10, 100, ACK, vec![]), (10, 100, ACK, vec![])]);
    assert!(!tcp.input(segment(100, 0, RST, &[]), now, |_| {}));
}

#[test]
fn data_beyond_the_advertised_window_is_trimmed_and_acknowledged() {
    let (mut tcp, _peer) = established_pair();
    tcp.rcv_adv.set(102);
    let mut replies = Vec::new();
    assert!(tcp.input(
        segment(100, 10, ACK | FIN, b"abcde"),
        Instant::now(),
        capture(&mut replies)
    ));
    assert_eq!(tcp.rcv_nxt, 102);
    assert!(!tcp.peer_fin);
    assert_eq!(replies.last().unwrap().1, 102);
}

#[test]
fn passive_close_ends_without_time_wait() {
    let (mut tcp, peer) = established_pair();
    let now = Instant::now();
    assert!(tcp.input(segment(100, 10, ACK | FIN, &[]), now, |_| {}));
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    let mut replies = Vec::new();
    assert!(tcp.poll(libc::POLLIN, &mut [0; 8192], now, capture(&mut replies)));
    assert_eq!(replies, [(10, 101, FIN | ACK, vec![])]);
    assert!(!tcp.input(segment(101, 11, ACK, &[]), now, |_| {}));
    assert!(!tcp.is_time_wait());
}

#[test]
fn syn_sent_rejects_a_wrong_ack_and_answers_a_simultaneous_open() {
    let (mut tcp, _peer) = established_pair();
    tcp.phase = Phase::SynSent;
    let now = Instant::now();
    tcp.poll(0, &mut [], now, |_| {});
    let mut replies = Vec::new();
    assert!(tcp.input(segment(40, 99, SYN | ACK, &[]), now, capture(&mut replies)));
    assert!(tcp.input(segment(40, 0, RST, &[]), now, capture(&mut replies)));
    assert_eq!(replies, [(99, 100, RST, vec![])]);
    assert!(tcp.phase == Phase::SynSent);
    replies.clear();
    assert!(tcp.input(segment(40, 0, SYN, &[]), now, capture(&mut replies)));
    assert_eq!(replies, [(10, 41, SYN | ACK, vec![])]);
    assert!(tcp.input(segment(41, 11, ACK, &[]), now, |_| {}));
    assert!(tcp.phase == Phase::Established);
}

#[test]
fn syn_received_resets_a_wrong_ack_without_closing() {
    let (mut tcp, _peer) = established_pair();
    tcp.phase = Phase::AckWait;
    tcp.snd_nxt = 11;
    let mut replies = Vec::new();
    assert!(tcp.input(
        segment(100, 50, ACK, &[]),
        Instant::now(),
        capture(&mut replies)
    ));
    assert_eq!(replies, [(50, 100, RST, vec![])]);
    assert!(tcp.phase == Phase::AckWait);
}

#[test]
fn window_opens_by_at_least_a_segment_and_never_shrinks() {
    let (mut tcp, _peer) = established_pair();
    tcp.rcv_adv.set(100);
    tcp.rx.resize(MAX_RECV_BUFFER - 400, 0);
    assert_eq!(tcp.advertised_window(ACK), 0);
    // Below one segment of new room, the window stays closed.
    tcp.rx.drain(..600);
    assert_eq!(tcp.advertised_window(ACK), 0);
    tcp.rx.drain(..tcp.mss);
    assert_eq!(usize::from(tcp.advertised_window(ACK)), tcp.mss + 1000);
    // Buffering data the guest sent within the window does not move the edge left.
    tcp.rcv_nxt += 100;
    tcp.rx.resize(MAX_RECV_BUFFER, 0);
    assert_eq!(usize::from(tcp.advertised_window(ACK)), tcp.mss + 900);
}

#[test]
fn retransmission_backs_off_and_gives_up_after_the_limit() {
    let (mut tcp, _peer) = established_pair();
    let start = Instant::now();
    tcp.send_flight(ACK, b"x".to_vec(), start, &mut |_| {});
    let first = tcp.deadline().unwrap();
    let mut replies = Vec::new();
    assert!(tcp.poll(0, &mut [], first, capture(&mut replies)));
    assert_eq!(replies, [(10, 100, ACK, b"x".to_vec())]);
    assert_eq!(tcp.deadline().unwrap() - first, (first - start) * 2);
    assert!(!tcp.poll(0, &mut [], first + DATA_GIVE_UP, |_| {}));
}

#[test]
fn three_duplicate_acks_retransmit_the_first_segment() {
    let (mut tcp, _peer) = established_pair();
    tcp.mss = 100;
    tcp.congestion = Congestion::new(100);
    tcp.tx.extend([0; 400]);
    let now = Instant::now();
    tcp.send_data(now, &mut |_| {});
    assert_eq!(tcp.flights.len(), 4);
    let mut replies = Vec::new();
    for _ in 0..3 {
        let dup = Segment {
            window: u16::MAX,
            ..segment(100, 10, ACK, &[])
        };
        assert!(tcp.input(dup, now, capture(&mut replies)));
    }
    assert_eq!(replies.len(), 1);
    assert_eq!((replies[0].0, replies[0].3.len()), (10, 100));
}

fn established_tcp_pair() -> (Tcp, TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    prepare_stream(stream.as_raw_fd()).unwrap();
    stream.set_nonblocking(true).unwrap();
    let mut tcp = Tcp::new(
        Some(HostSocket::connected(stream)),
        10,
        1500,
        Phase::Established,
    );
    tcp.rcv_nxt = 100;
    tcp.rcv_adv.set(100 + MAX_RECV_BUFFER as u32);
    tcp.peer_window = u16::MAX as usize;
    (tcp, peer)
}

#[test]
fn guest_urgent_data_reaches_the_host_out_of_band() {
    let (mut tcp, peer) = established_tcp_pair();
    let urgent = Segment {
        urgent: 2,
        ..segment(100, 10, ACK | URG, b"abc")
    };
    assert!(tcp.input(urgent, Instant::now(), |_| {}));
    let mut byte = [0; 1];
    // macOS delivers loopback packets asynchronously.
    let deadline = Instant::now() + Duration::from_secs(1);
    let oob = loop {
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
    let sent = unsafe { libc::send(peer.as_raw_fd(), b"z".as_ptr().cast(), 1, libc::MSG_OOB) };
    assert_eq!(sent, 1);
    wait_queued(tcp.as_raw_fd(), 3);
    // macOS does not report urgent data as POLLPRI.
    let mut fd = libc::pollfd {
        fd: tcp.as_raw_fd(),
        events: libc::POLLPRI,
        revents: 0,
    };
    unsafe { libc::poll(&mut fd, 1, 0) };
    let mut segments = Vec::new();
    assert!(tcp.poll(
        fd.revents | libc::POLLIN,
        &mut [0; 8192],
        Instant::now(),
        |reply| {
            segments.push((
                reply.seq,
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
    Segment {
        seq,
        ack: 10,
        flags: ACK | PSH,
        window: 4096,
        mss: None,
        window_scale: None,
        urgent: 0,
        payload,
    }
}

fn dns_connection(targets: Vec<SocketAddr>, now: Instant) -> Tcp {
    let syn = Segment {
        flags: SYN,
        ack: 0,
        ..dns_segment(99, &[])
    };
    let mut tcp = Tcp::outbound_dns(targets, syn, 9, 1500, now);
    let mut replies = Vec::new();
    assert!(tcp.poll(0, &mut [], now, capture(&mut replies)));
    assert_eq!(replies[0].2, SYN | ACK);
    assert!(tcp.input(dns_segment(100, &[]), now, |_| {}));
    tcp
}

#[test]
fn dns_hosts_without_upstream() {
    let now = Instant::now();
    let mut tcp = dns_connection(vec![], now);
    let query = b"\x00\x1b\x00\x01\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x09localhost\x00\x00\x01\x00\x01";
    let mut replies = Vec::new();
    assert!(tcp.input(dns_segment(100, query), now, capture(&mut replies)));
    let response = &replies.iter().find(|r| !r.3.is_empty()).unwrap().3;
    assert_eq!(
        usize::from(u16::from_be_bytes([response[0], response[1]])),
        response.len() - 2
    );
    assert_eq!(&response[2..8], b"\x00\x01\x81\x80\x00\x01");
    assert_ne!(&response[8..10], &[0, 0]);
    assert_eq!(&response[14..query.len()], &query[14..]);
    assert!(tcp.host.is_none());
    let fin = Segment {
        flags: FIN | ACK,
        ..dns_segment(100 + query.len() as u32, &[])
    };
    assert!(tcp.input(fin, now, capture(&mut replies)));
    assert!(replies.iter().any(|r| r.2 & FIN != 0));
}

fn dns_localhost_pair() -> (Tcp, TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (peer, _) = listener.accept().unwrap();
    peer.set_nonblocking(true).unwrap();
    stream.set_nonblocking(true).unwrap();
    let mut tcp = dns_connection(vec![], Instant::now());
    tcp.host = Some(HostSocket::connected(stream));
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
    assert!(tcp.input(dns_segment(100, &frame[..1]), now, |_| {}));
    assert!(tcp.host.is_none());
    assert!(tcp.input(dns_segment(101, &frame[1..]), now, |_| {}));
    assert_eq!(tcp.deadline(), Some(now + DNS_CONNECT_TIMEOUT));
    assert_eq!(tcp.events(), libc::POLLOUT);
    assert!(tcp.poll(0, &mut [], now + DNS_CONNECT_TIMEOUT, |_| {}));
    assert_eq!(tcp.deadline(), Some(now + 2 * DNS_CONNECT_TIMEOUT));
    let mut fd = libc::pollfd {
        fd: tcp.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut fd, 1, 1000) }, 1);
    assert_eq!(
        tcp.host.as_ref().unwrap().stream.peer_addr().unwrap(),
        second.local_addr().unwrap()
    );
    let mut replies = Vec::new();
    assert!(tcp.poll(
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
    let mut dns = DnsTcp::new(Vec::new(), Instant::now());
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
    let (mut tcp, mut peer) = established_pair();
    tcp.dns = Some(DnsTcp::new(Vec::new(), Instant::now()));
    peer.set_nonblocking(true).unwrap();
    let frame = dns_query_frame();
    let now = Instant::now();
    let split = 7;
    assert!(tcp.input(dns_segment(100, &frame[..split]), now, |_| {},));
    let mut received = [0; 64];
    assert_eq!(
        peer.read(&mut received).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(tcp.input(
        dns_segment(100 + split as u32, &frame[split..]),
        now,
        |_| {},
    ));
    let count = peer.read(&mut received).unwrap();
    assert_eq!(&received[..count], &frame);
}

#[test]
fn dns_localhost_returns_only_a_matching_validated_response() {
    let (mut tcp, mut peer) = dns_localhost_pair();
    let frame = dns_query_frame();
    let now = Instant::now();
    assert!(tcp.input(dns_segment(100, &frame), now, |_| {}));
    wait_readable(peer.as_raw_fd());
    let mut query_wire = [0; 64];
    let count = peer.read(&mut query_wire).unwrap();
    assert_eq!(&query_wire[..count], &frame);

    let mut response = frame[2..].to_vec();
    response[2] = 0x81;
    response[3] = 0x80;
    let mut response_frame = vec![0, response.len() as u8];
    response_frame.extend_from_slice(&response);
    peer.write_all(&response_frame).unwrap();
    wait_readable(tcp.as_raw_fd());
    let mut replies = Vec::new();
    assert!(tcp.poll(libc::POLLIN, &mut [0; 8192], now, capture(&mut replies)));
    let bytes: Vec<u8> = replies
        .iter()
        .flat_map(|reply| reply.3.iter().copied())
        .collect();
    assert_eq!(bytes, response_frame);
    assert!(tcp.dns.as_ref().unwrap().questions.is_empty());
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
    wait_readable(tcp.as_raw_fd());
    let mut replies = Vec::new();
    assert!(tcp.poll(
        libc::POLLIN,
        &mut [0; 8192],
        Instant::now(),
        capture(&mut replies)
    ));
    assert!(replies.iter().all(|reply| reply.3.is_empty()));
    drop(peer);
    wait_readable(tcp.as_raw_fd());
    assert!(tcp.poll(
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
    let (mut tcp, mut peer) = established_pair();
    tcp.dns = Some(DnsTcp::new(Vec::new(), Instant::now()));
    peer.set_nonblocking(true).unwrap();
    let malformed = [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let now = Instant::now();
    let mut replies = Vec::new();
    assert!(!tcp.input(dns_segment(100, &malformed), now, capture(&mut replies),));
    assert!(replies.iter().any(|reply| reply.2 & RST != 0));
    let mut received = [0; 32];
    assert_eq!(
        peer.read(&mut received).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn partial_ack_trims_retransmission_to_unacknowledged_suffix() {
    let (mut tcp, _peer) = established_pair();
    tcp.send_flight(ACK, b"hello".to_vec(), Instant::now(), &mut |_| {});
    tcp.acknowledge(12, Instant::now(), &mut |_| {});
    let flight = tcp.flights.front().unwrap();
    assert_eq!(flight.seq, 12);
    assert_eq!(flight.data, b"llo");
}

#[test]
fn full_transmit_queue_pauses_host_poll_until_guest_makes_room() {
    let (mut tcp, _peer) = established_pair();
    tcp.tx.resize(MAX_BUFFER, 0);
    tcp.peer_window = 0;
    assert_eq!(tcp.events(), 0);
    tcp.peer_window = 1;
    tcp.send_data(Instant::now(), &mut |_| {});
    assert_ne!(tcp.events() & libc::POLLIN, 0);
}

#[test]
fn zero_window_probe_does_not_consume_queued_data_or_sequence() {
    let (mut tcp, mut peer) = established_pair();
    assert_eq!(tcp.deadline(), None);
    peer.write_all(b"x").unwrap();
    let now = Instant::now();
    assert!(tcp.input(
        Segment {
            seq: tcp.rcv_nxt,
            ack: tcp.snd_nxt,
            flags: ACK,
            window: 0,
            mss: None,
            window_scale: None,
            urgent: 0,
            payload: &[],
        },
        now,
        |_| {},
    ));
    let deadline = now + INITIAL_PERSIST;
    assert!(tcp.poll(libc::POLLIN, &mut [0; 8192], now, |_| {}));
    assert_eq!(tcp.deadline(), Some(deadline));
    let mut replies = Vec::new();
    tcp.poll(0, &mut [], deadline, capture(&mut replies));
    assert_eq!(tcp.tx, VecDeque::from(*b"x"));
    assert_eq!(tcp.snd_nxt, 10);
    assert!(replies.iter().any(|reply| reply.0 == 9 && reply.3 == b"x"));
    assert_eq!(tcp.deadline(), Some(deadline + INITIAL_PERSIST * 2));
}

#[test]
fn half_close_preserves_guest_writes_and_time_wait() {
    let (mut tcp, mut peer) = established_pair();
    let now = Instant::now();
    let mut replies = Vec::new();
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(tcp.poll(libc::POLLIN, &mut [0; 8192], now, capture(&mut replies)));
    assert_eq!(replies.iter().filter(|reply| reply.2 & FIN != 0).count(), 1);
    let guest_fin = Segment {
        seq: tcp.rcv_nxt,
        ack: tcp.snd_nxt,
        flags: ACK | FIN,
        window: u16::MAX,
        mss: None,
        window_scale: None,
        urgent: 0,
        payload: b"x",
    };
    // The host's FIN leaves the other direction open.
    assert!(tcp.input(guest_fin, now, capture(&mut replies)));
    assert!(tcp.is_time_wait());
    let mut received = Vec::new();
    peer.read_to_end(&mut received).unwrap();
    assert_eq!(received, b"x");
    assert_eq!(replies.iter().filter(|reply| reply.2 & FIN != 0).count(), 1);
    replies.clear();
    assert!(tcp.input(guest_fin, now, capture(&mut replies),));
    assert!(replies.iter().any(|reply| reply.2 & ACK != 0));
    assert!(!tcp.poll(0, &mut [], now + TIME_WAIT, |_| {}));
}

fn closed_by_both(now: Instant) -> Tcp {
    let (mut tcp, peer) = established_pair();
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(tcp.poll(libc::POLLIN, &mut [0; 8192], now, |_| {}));
    let fin = Segment {
        seq: tcp.rcv_nxt,
        ack: tcp.snd_nxt,
        flags: ACK | FIN,
        window: u16::MAX,
        mss: None,
        window_scale: None,
        urgent: 0,
        payload: &[],
    };
    assert!(tcp.input(fin, now, |_| {}));
    assert!(tcp.is_time_wait());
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
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let mut tcp = Tcp::inbound(stream, 10, 1500).unwrap();
    assert!(tcp.poll(0, &mut [], Instant::now(), |_| {}));
    assert!(tcp.guest_unreachable(1, 10));
    assert!(tcp.guest_unreachable(3, 11));
    assert!(!tcp.guest_unreachable(3, 10));
}
