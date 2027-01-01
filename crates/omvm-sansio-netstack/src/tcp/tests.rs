use super::*;

fn segment(seq: u32, ack: u32, flags: u8, payload: &[u8]) -> Segment<'_> {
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

fn established() -> Tcp {
    let mut tcp = Tcp::new(Seq(10), 1500, Phase::Established);
    tcp.rcv_nxt = Seq(100);
    tcp.rcv_adv = tcp.rcv_nxt + MAX_RECV_BUFFER;
    tcp.peer_window = u16::MAX as usize;
    tcp
}

fn drive(
    tcp: &mut Tcp,
    segment: Segment<'_>,
    now: Instant,
    mut send: impl FnMut(Reply<'_>),
) -> bool {
    let open = match tcp.input(segment, now) {
        Err(Closed) => false,
        Ok(Input::Handled) => true,
        Ok(Input::Flush { .. }) => {
            tcp.acknowledge_received();
            tcp.finish(now, true).is_ok()
        }
    };
    while let Some(reply) = tcp.poll_transmit() {
        send(reply);
    }
    open
}

#[test]
fn mss_is_limited_by_mtu_and_offer() {
    assert_eq!(segment_mss(1500, Some(1200)), 1200);
    assert_eq!(segment_mss(576, Some(1460)), 536);
    assert_eq!(segment_mss(1500, None), 536);
}

#[test]
fn syn_windows_are_unscaled_and_negotiated_shifts_are_independent() {
    let mut tcp = established();
    tcp.phase = Phase::SynSent;
    let now = Instant::now();
    let _ = tcp.poll(now);
    {
        let reply = tcp.poll_transmit().unwrap();
        assert_eq!(reply.flags, SYN);
        assert_eq!(reply.window_scale, Some(WINDOW_SCALE));
        assert_eq!(reply.window, u16::MAX);
    }
    let syn_ack = Segment {
        window_scale: Some(7),
        ..segment(40, 11, SYN | ACK, &[])
    };
    assert!(drive(&mut tcp, syn_ack, now, |reply| {
        assert_eq!(reply.flags, ACK);
        assert_eq!(reply.window_scale, None);
        assert_eq!(reply.window, u16::MAX);
    }));
    assert_eq!(tcp.peer_window, 4096);
    // A forwarded server may retry if the final handshake ACK was lost.
    let mut replies = Vec::new();
    assert!(drive(&mut tcp, syn_ack, now, capture(&mut replies)));
    assert_eq!(replies, [(11, 41, ACK, vec![])]);
    let ack = Segment {
        seq: Seq(41),
        flags: ACK,
        window_scale: None,
        urgent: 0,
        ..syn_ack
    };
    assert!(drive(&mut tcp, ack, now, |_| {}));
    assert_eq!(tcp.peer_window, 4096 << 7);
    assert_eq!(scale_window(4096, None), 4096);
}

#[test]
fn filling_a_gap_acknowledges_buffered_bytes_once_across_wrap() {
    let mut tcp = established();
    tcp.rcv_nxt = Seq(u32::MAX - 1);
    tcp.rcv_adv = Seq(6);
    let now = Instant::now();
    for (seq, data, ack) in [
        (0, b"cd".as_slice(), u32::MAX - 1),
        (2, b"ef", u32::MAX - 1),
        (u32::MAX - 1, b"abc", 4),
    ] {
        let mut replies = Vec::new();
        assert!(drive(
            &mut tcp,
            segment(seq, 10, ACK, data),
            now,
            capture(&mut replies)
        ));
        assert_eq!(replies, [(10, ack, ACK, vec![])]);
    }

    assert_eq!(tcp.received().0, b"abcdef");
}

#[test]
fn partially_overlapping_retransmission_only_appends_new_suffix() {
    let mut tcp = established();
    // "a" reached the host; "bc" is acknowledged but still buffered.
    tcp.rx.extend(b"bc");
    tcp.rcv_nxt = Seq(103);
    let mut replies = Vec::new();
    assert!(drive(
        &mut tcp,
        segment(100, 10, ACK | PSH, b"abcde"),
        Instant::now(),
        capture(&mut replies),
    ));
    assert_eq!(tcp.received().0, b"bcde");
    assert_eq!(tcp.rcv_nxt, Seq(105));
}

#[test]
fn unacceptable_segments_are_acknowledged_and_dropped() {
    let mut tcp = established();
    let now = Instant::now();
    let mut replies = Vec::new();
    let beyond = 100 + MAX_RECV_BUFFER as u32;
    assert!(drive(
        &mut tcp,
        segment(beyond, 10, ACK, b"x"),
        now,
        capture(&mut replies)
    ));
    // ACKs for data not yet sent are rejected too.
    assert!(drive(
        &mut tcp,
        segment(100, 11, ACK, b"x"),
        now,
        capture(&mut replies)
    ));
    // A segment without ACK carries no data.
    assert!(drive(
        &mut tcp,
        segment(100, 0, PSH, b"x"),
        now,
        capture(&mut replies)
    ));
    assert_eq!(replies, [(10, 100, ACK, vec![]), (10, 100, ACK, vec![])]);
    assert_eq!(tcp.rcv_nxt, Seq(100));
    assert!(tcp.rx.is_empty());
}

#[test]
fn rst_closes_only_at_the_expected_sequence_and_syn_gets_a_challenge_ack() {
    let mut tcp = established();
    let now = Instant::now();
    let mut replies = Vec::new();
    assert!(drive(
        &mut tcp,
        segment(99, 0, RST, &[]),
        now,
        capture(&mut replies)
    ));
    assert!(replies.is_empty());
    assert!(drive(
        &mut tcp,
        segment(101, 0, RST, &[]),
        now,
        capture(&mut replies)
    ));
    // A new connection on the same ports while the NAT still holds the old one.
    assert!(drive(
        &mut tcp,
        segment(5000, 0, SYN, &[]),
        now,
        capture(&mut replies)
    ));
    assert_eq!(replies, [(10, 100, ACK, vec![]), (10, 100, ACK, vec![])]);
    assert!(!drive(&mut tcp, segment(100, 0, RST, &[]), now, |_| {}));
}

#[test]
fn data_beyond_the_advertised_window_is_trimmed_and_acknowledged() {
    let mut tcp = established();
    tcp.rcv_adv = Seq(102);
    let mut replies = Vec::new();
    assert!(drive(
        &mut tcp,
        segment(100, 10, ACK | FIN, b"abcde"),
        Instant::now(),
        capture(&mut replies)
    ));
    assert_eq!(tcp.rcv_nxt, Seq(102));
    assert!(!tcp.peer_finished());
    assert_eq!(replies.last().unwrap().1, 102);
}

#[test]
fn syn_sent_rejects_a_wrong_ack_and_answers_a_simultaneous_open() {
    let mut tcp = established();
    tcp.phase = Phase::SynSent;
    let now = Instant::now();
    let _ = tcp.poll(now);
    tcp.poll_transmit().unwrap();
    let mut replies = Vec::new();
    assert!(drive(
        &mut tcp,
        segment(40, 99, SYN | ACK, &[]),
        now,
        capture(&mut replies)
    ));
    assert!(drive(
        &mut tcp,
        segment(40, 0, RST, &[]),
        now,
        capture(&mut replies)
    ));
    assert_eq!(replies, [(99, 100, RST, vec![])]);
    assert!(tcp.phase == Phase::SynSent);
    replies.clear();
    assert!(drive(
        &mut tcp,
        segment(40, 0, SYN, &[]),
        now,
        capture(&mut replies)
    ));
    assert_eq!(replies, [(10, 41, SYN | ACK, vec![])]);
    assert!(drive(&mut tcp, segment(41, 11, ACK, &[]), now, |_| {}));
    assert!(tcp.phase == Phase::Established);
}

#[test]
fn syn_received_resets_a_wrong_ack_without_closing() {
    let mut tcp = established();
    tcp.phase = Phase::AckWait;
    tcp.snd_nxt = Seq(11);
    let mut replies = Vec::new();
    assert!(drive(
        &mut tcp,
        segment(100, 50, ACK, &[]),
        Instant::now(),
        capture(&mut replies)
    ));
    assert_eq!(replies, [(50, 100, RST, vec![])]);
    assert!(tcp.phase == Phase::AckWait);
}

#[test]
fn partial_delivery_reopens_the_window_once_at_one_mss() {
    let mut tcp = established();
    tcp.rcv_adv = tcp.rcv_nxt;
    tcp.rx.resize(MAX_RECV_BUFFER, 0);
    tcp.consume(tcp.mss - 1);
    assert!(!tcp.acknowledge_received());
    assert!(tcp.poll_transmit().is_none());
    tcp.consume(1);
    assert!(!tcp.acknowledge_received());
    assert_eq!(tcp.poll_transmit().unwrap().window as usize, tcp.mss);
    assert!(!tcp.acknowledge_received());
    assert!(tcp.poll_transmit().is_none());
}

#[test]
fn window_opens_by_at_least_a_segment_and_never_shrinks() {
    let mut tcp = established();
    tcp.rcv_adv = Seq(100);
    tcp.rx.resize(MAX_RECV_BUFFER - 400, 0);
    assert_eq!(tcp.advertised_window(ACK), 0);
    // Below one segment of new room, the window stays closed.
    tcp.rx.drain(..600);
    assert_eq!(tcp.advertised_window(ACK), 0);
    tcp.rx.drain(..tcp.mss);
    assert_eq!(usize::from(tcp.advertised_window(ACK)), tcp.mss + 1000);
    // Buffering data the guest sent within the window does not move the edge left.
    tcp.rcv_nxt = tcp.rcv_nxt + 100;
    tcp.rx.resize(MAX_RECV_BUFFER, 0);
    assert_eq!(usize::from(tcp.advertised_window(ACK)), tcp.mss + 900);
}

#[test]
fn retransmission_backs_off_and_gives_up_after_the_limit() {
    let mut tcp = established();
    let start = Instant::now();
    tcp.send_flight(ACK, b"x".to_vec(), start);
    while tcp.poll_transmit().is_some() {}
    let first = tcp.deadline().unwrap();
    let mut replies = Vec::new();
    assert!(matches!(tcp.poll(first), Ok(Input::Flush { .. })));
    capture(&mut replies)(tcp.poll_transmit().unwrap());
    assert_eq!(replies, [(10, 100, ACK, b"x".to_vec())]);
    assert_eq!(tcp.deadline().unwrap() - first, (first - start) * 2);
    assert!(matches!(tcp.poll(first + DATA_GIVE_UP), Err(Closed)));
}

#[test]
fn three_duplicate_acks_retransmit_the_first_segment() {
    let mut tcp = established();
    tcp.mss = 100;
    tcp.congestion = Congestion::new(100);
    tcp.tx.extend([0; 400]);
    let now = Instant::now();
    tcp.send_data(now);
    while tcp.poll_transmit().is_some() {}
    assert_eq!(tcp.flights.len(), 4);
    let mut replies = Vec::new();
    for _ in 0..3 {
        let dup = Segment {
            window: u16::MAX,
            ..segment(100, 10, ACK, &[])
        };
        assert!(drive(&mut tcp, dup, now, capture(&mut replies)));
    }

    assert_eq!(replies.len(), 1);
    assert_eq!((replies[0].0, replies[0].3.len()), (10, 100));
}

#[test]
fn partial_ack_trims_retransmission_to_unacknowledged_suffix() {
    let mut tcp = established();
    tcp.send_flight(ACK, b"hello".to_vec(), Instant::now());
    while tcp.poll_transmit().is_some() {}
    tcp.acknowledge(Seq(12), Instant::now());
    assert!(tcp.poll_transmit().is_none());
    let flight = tcp.flights.front().unwrap();
    assert_eq!(flight.seq, Seq(12));
    assert_eq!(flight.data, b"llo");
}

#[test]
fn zero_window_probe_does_not_consume_queued_data_or_sequence() {
    let mut tcp = established();
    assert_eq!(tcp.deadline(), None);

    let now = Instant::now();
    assert!(drive(
        &mut tcp,
        Segment {
            window: 0,
            ..segment(100, 10, ACK, &[])
        },
        now,
        |_| {},
    ));
    let deadline = now + INITIAL_PERSIST;
    tcp.transmit(b"x");
    tcp.finish(now, true).unwrap();
    assert_eq!(tcp.deadline(), Some(deadline));
    let mut replies = Vec::new();
    let _ = tcp.poll(deadline);
    tcp.finish(deadline, false).unwrap();
    capture(&mut replies)(tcp.poll_transmit().unwrap());
    assert_eq!(tcp.tx, VecDeque::from(*b"x"));
    assert_eq!(tcp.snd_nxt, Seq(10));
    assert!(replies.iter().any(|reply| reply.0 == 9 && reply.3 == b"x"));
    assert_eq!(tcp.deadline(), Some(deadline + INITIAL_PERSIST * 2));
}

#[test]
fn passive_open_waits_for_connection_and_fin_waits_for_delivery() {
    let now = Instant::now();
    let mut tcp = Tcp::passive(segment(99, 0, SYN, &[]), Seq(9), 1500);
    assert!(matches!(tcp.poll(now), Ok(Input::Handled)));
    tcp.connected();
    let mut replies = Vec::new();
    assert!(matches!(tcp.poll(now), Ok(Input::Flush { .. })));
    capture(&mut replies)(tcp.poll_transmit().unwrap());
    assert_eq!(replies, [(9, 100, SYN | ACK, vec![])]);
    let urgent = Segment {
        urgent: 2,
        ..segment(100, 10, ACK | URG, b"a")
    };
    assert!(drive(&mut tcp, urgent, now, |_| {}));
    assert_eq!(tcp.received(), (&b"a"[..], false));
    tcp.consume(1);
    assert_eq!(tcp.received(), (&[][..], false));
    assert!(drive(
        &mut tcp,
        segment(101, 10, ACK | FIN, b"bc"),
        now,
        |_| {}
    ));
    assert_eq!(tcp.received(), (&b"b"[..], true));
    tcp.consume(1);
    assert!(!tcp.acknowledge_received());
    assert_eq!(tcp.received(), (&b"c"[..], false));
    tcp.consume(1);
    assert!(tcp.acknowledge_received());
    assert_eq!(tcp.poll_transmit().unwrap().ack, Seq(103));
    assert_eq!(tcp.poll_transmit().unwrap().ack, Seq(104));
    assert!(!tcp.acknowledge_received());
    assert!(tcp.poll_transmit().is_none());
}

#[test]
#[should_panic(expected = "drain TCP output before the next event")]
fn poll_requires_draining_the_previous_turn() {
    let mut tcp = Tcp::active(Seq(10), 1500);
    let now = Instant::now();
    let _ = tcp.poll(now);
    let _ = tcp.poll(now);
}

#[test]
fn queued_payloads_precede_the_final_reset() {
    let mut tcp = established();
    tcp.mss = 3;
    tcp.transmit(b"abcdef");
    tcp.finish(Instant::now(), true).unwrap();
    tcp.reset_and_close();
    for (seq, expected) in [(10, b"abc"), (13, b"def")] {
        let reply = tcp.poll_transmit().unwrap();
        assert_eq!(reply.seq, Seq(seq));
        assert_eq!(reply.payload, expected);
    }
    let reset = tcp.poll_transmit().unwrap();
    assert_eq!((reset.seq, reset.flags), (Seq(16), RST | ACK));
    assert!(tcp.poll_transmit().is_none());
}
