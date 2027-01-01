use super::*;
use crate::tcp::{ACK, Reply, SYN, Seq};
use std::net::SocketAddrV4;
use std::time::Instant;

const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GW: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const GUEST_MAC: Mac = [0x02, 0, 0, 0, 0, 15];
const SYN_ACK: Reply<'static> = Reply {
    seq: Seq(11),
    ack: Seq(22),
    flags: SYN | ACK,
    window: 4096,
    mss: Some(1460),
    window_scale: None,
    urgent: 0,
    payload: &[],
};

#[test]
fn udp_round_trip_and_bad_checksum() {
    let src = SocketAddrV4::new(GUEST, 5000);
    let dst = SocketAddrV4::new(GW, 53);
    let mut frame = Vec::new();
    assert!(send_udp(GATEWAY_MAC, src, dst, b"hello", &mut frame));
    let parsed = parse(&frame, GUEST).unwrap();
    for len in 0..parsed.payload.len() {
        assert!(udp(GUEST, GW, &parsed.payload[..len]).is_none());
    }
    assert_eq!(
        udp(*src.ip(), *dst.ip(), parsed.payload).unwrap().2,
        b"hello"
    );
    *frame.last_mut().unwrap() ^= 1;
    let parsed = parse(&frame, GUEST).unwrap();
    assert!(udp(*src.ip(), *dst.ip(), parsed.payload).is_none());
}

#[test]
fn tcp_round_trip() {
    let src = SocketAddrV4::new(GUEST, 5000);
    let dst = SocketAddrV4::new(GW, 80);
    let mut frame = Vec::new();
    assert!(send_tcp(
        GATEWAY_MAC,
        src,
        dst,
        Reply {
            payload: b"hello",
            ..SYN_ACK
        },
        &mut frame,
    ));
    let parsed = parse(&frame, GUEST).unwrap();
    let (src_port, dst_port, segment) = tcp(*src.ip(), *dst.ip(), parsed.payload).unwrap();
    assert_eq!((src_port, dst_port), (5000, 80));
    assert_eq!(
        (segment.seq, segment.ack, segment.flags),
        (Seq(11), Seq(22), 0x12)
    );
    assert_eq!(segment.mss, Some(1460));
    assert_eq!(segment.window_scale, None);
    assert_eq!(segment.payload, b"hello");
    *frame.last_mut().unwrap() ^= 1;
    let parsed = parse(&frame, GUEST).unwrap();
    assert!(tcp(*src.ip(), *dst.ip(), parsed.payload).is_none());
}

#[test]
fn tcp_window_scale_option_round_trip() {
    let src = SocketAddrV4::new(GUEST, 5000);
    let dst = SocketAddrV4::new(GW, 80);
    let mut packet = Vec::new();
    assert!(send_tcp(
        GATEWAY_MAC,
        src,
        dst,
        Reply {
            window_scale: Some(2),
            ..SYN_ACK
        },
        &mut packet,
    ));
    let parsed = parse(&packet, GUEST).unwrap();
    let (_, _, segment) = tcp(*src.ip(), *dst.ip(), parsed.payload).unwrap();
    assert_eq!(segment.window_scale, Some(2));
}

#[test]
fn fragmentation_reassembles_and_rejects_overlap() {
    let src = SocketAddrV4::new(GUEST, 5000);
    let dst = SocketAddrV4::new(GW, 53);
    let data = vec![0x5a; 200];
    let mut frame = Vec::new();
    assert!(send_udp(GATEWAY_MAC, src, dst, &data, &mut frame));
    let frames = ip_fragments(&frame, 42, 68).unwrap();
    assert!(frames.len() > 1);
    let now = Instant::now();
    let mut reassembler = Reassembler::default();
    let complete = frames
        .iter()
        .rev()
        .find_map(|frame| reassembler.push(parse(frame, GUEST).unwrap(), now));
    assert_eq!(udp(GUEST, GW, &complete.unwrap().payload).unwrap().2, data);
    let mut pieces = frames.iter().map(|frame| parse(frame, GUEST).unwrap());
    let first = pieces.next().unwrap();
    let mut reassembler = Reassembler::default();
    assert!(reassembler.push(first, now).is_none());
    assert!(reassembler.push(first, now).is_none());
}

#[test]
fn arp_responds_only_to_gateway_request() {
    let mut frame = [0; 42];
    frame[..6].fill(0xff);
    frame[6..12].copy_from_slice(&GUEST_MAC);
    frame[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    frame[14..16].copy_from_slice(&1u16.to_be_bytes());
    frame[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
    frame[18] = 6;
    frame[19] = 4;
    frame[20..22].copy_from_slice(&1u16.to_be_bytes());
    frame[22..28].copy_from_slice(&GUEST_MAC);
    frame[28..32].copy_from_slice(&GUEST.octets());
    for (target, answered) in [
        (GW, true),
        (Ipv4Addr::new(10, 0, 2, 5), true),
        (GUEST, false),
        (Ipv4Addr::new(10, 0, 2, 255), false),
        (Ipv4Addr::new(10, 0, 3, 5), false),
    ] {
        frame[38..42].copy_from_slice(&target.octets());
        let reply = arp(&frame, GUEST);
        assert_eq!(reply.is_some(), answered, "{target}");
        if let Some(reply) = reply {
            assert_eq!(be16(&reply, 20), Some(2));
            assert_eq!(reply[28..32], target.octets());
            assert_eq!(&reply[38..42], &GUEST.octets());
        }
    }
}

#[test]
fn echo_request_and_icmp_reply_round_trip() {
    let mut request = vec![8, 0, 0, 0, 0x12, 0x34, 0, 1];
    let sum = checksum(&request);
    request[2..4].copy_from_slice(&sum.to_be_bytes());
    assert_eq!(echo_request(&request), Some(0x1234));

    let mut frame = Vec::new();
    assert!(echo(GATEWAY_MAC, GUEST, GW, &request, &mut frame));
    let reply = &frame[ETH_LEN + IPV4_MIN_LEN..];
    assert_eq!(&reply[4..], &request[4..]);
    assert_eq!(reply[0], 0);
    assert_eq!(checksum(reply), 0);
    assert!(send_icmp(GATEWAY_MAC, GUEST, GW, reply, &mut Vec::new()));
}

#[test]
fn generic_ipv4_fragmenter_reassembles_icmp() {
    let mut icmp = vec![0; 203];
    icmp[0] = 0;
    let sum = checksum(&icmp);
    icmp[2..4].copy_from_slice(&sum.to_be_bytes());
    let mut frame = Vec::new();
    assert!(send_icmp(GATEWAY_MAC, GUEST, GW, &icmp, &mut frame));
    let fragments = ip_fragments(&frame, 99, 68).unwrap();
    assert!(fragments.len() > 1);
    assert!(
        fragments
            .iter()
            .all(|fragment| fragment.len() <= ETH_LEN + 68)
    );
    let now = Instant::now();
    let mut reassembler = Reassembler::default();
    let complete = fragments
        .iter()
        .rev()
        .find_map(|fragment| reassembler.push(parse(fragment, GUEST).unwrap(), now));
    assert_eq!(complete.unwrap().payload, icmp);
}
