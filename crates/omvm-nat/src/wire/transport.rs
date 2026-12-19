//! TCP and UDP decoding and encoding.

use super::*;
use crate::tcp::{Reply, SYN, Segment};
use crate::{TCP, UDP};
use std::net::SocketAddrV4;

pub(crate) fn tcp(src: Ipv4Addr, dst: Ipv4Addr, data: &[u8]) -> Option<(u16, u16, Segment<'_>)> {
    if data.len() < 20 || !transport_checksum(src, dst, TCP, data) {
        return None;
    }
    let header_len = usize::from(data[12] >> 4) * 4;
    if header_len < 20 || header_len > data.len() {
        return None;
    }
    let mut mss = None;
    let mut window_scale = None;
    let mut i = 20;
    while i < header_len {
        match data[i] {
            0 => break,
            1 => i += 1,
            kind => {
                let len = usize::from(*data.get(i + 1)?);
                if len < 2 || i + len > header_len {
                    return None;
                }
                if kind == 2 {
                    if len != 4 || mss.is_some() {
                        return None;
                    }
                    mss = Some(be16(data, i + 2)?);
                } else if kind == 3 {
                    if len != 3 || window_scale.is_some() {
                        return None;
                    }
                    window_scale = Some(data[i + 2].min(14));
                }
                i += len;
            }
        }
    }
    Some((
        be16(data, 0)?,
        be16(data, 2)?,
        Segment {
            seq: be32(data, 4)?,
            ack: be32(data, 8)?,
            flags: data[13],
            window: be16(data, 14)?,
            mss,
            window_scale,
            urgent: be16(data, 18)?,
            payload: &data[header_len..],
        },
    ))
}

pub(crate) fn udp(src: Ipv4Addr, dst: Ipv4Addr, data: &[u8]) -> Option<(u16, u16, &[u8])> {
    if data.len() < 8 {
        return None;
    }
    let len = usize::from(be16(data, 4)?);
    if len < 8 || len != data.len() {
        return None;
    }
    let sum = be16(data, 6)?;
    if sum != 0 && !transport_checksum(src, dst, UDP, data) {
        return None;
    }
    Some((be16(data, 0)?, be16(data, 2)?, &data[8..]))
}

pub(crate) fn send_tcp(
    mac: Mac,
    src: SocketAddrV4,
    dst: SocketAddrV4,
    s: Reply<'_>,
    packet: &mut Vec<u8>,
) -> bool {
    let syn = s.flags & SYN != 0;
    let mss = s.mss.filter(|_| syn);
    let scale = s.window_scale.filter(|_| syn);
    let mss_len = usize::from(mss.is_some()) * 4;
    let header_len = 20 + mss_len + usize::from(scale.is_some()) * 4;
    let ip_len = IPV4_MIN_LEN + header_len + s.payload.len();
    if ip_len > u16::MAX as usize {
        return false;
    }
    ipv4_frame(packet, mac, *src.ip(), *dst.ip(), TCP, ip_len);
    let tcp = packet.len();
    packet.resize(tcp + header_len, 0);
    packet[tcp..tcp + 2].copy_from_slice(&src.port().to_be_bytes());
    packet[tcp + 2..tcp + 4].copy_from_slice(&dst.port().to_be_bytes());
    packet[tcp + 4..tcp + 8].copy_from_slice(&s.seq.to_be_bytes());
    packet[tcp + 8..tcp + 12].copy_from_slice(&s.ack.to_be_bytes());
    packet[tcp + 12] = ((header_len / 4) as u8) << 4;
    packet[tcp + 13] = s.flags;
    packet[tcp + 14..tcp + 16].copy_from_slice(&s.window.to_be_bytes());
    packet[tcp + 18..tcp + 20].copy_from_slice(&s.urgent.to_be_bytes());
    if let Some(mss) = mss {
        packet[tcp + 20..tcp + 22].copy_from_slice(&[2, 4]);
        packet[tcp + 22..tcp + 24].copy_from_slice(&mss.to_be_bytes());
    }
    if let Some(scale) = scale {
        let offset = tcp + 20 + mss_len;
        packet[offset..offset + 4].copy_from_slice(&[1, 3, 3, scale]);
    }
    packet.extend_from_slice(s.payload);
    let sum = transport_sum(*src.ip(), *dst.ip(), TCP, &packet[tcp..]);
    packet[tcp + 16..tcp + 18].copy_from_slice(&sum.to_be_bytes());
    true
}

pub(crate) fn send_udp(
    mac: Mac,
    src: SocketAddrV4,
    dst: SocketAddrV4,
    data: &[u8],
    packet: &mut Vec<u8>,
) -> bool {
    if data.len() > MAX_UDP_PAYLOAD {
        return false;
    }
    let len = 8 + data.len();
    ipv4_frame(packet, mac, *src.ip(), *dst.ip(), UDP, IPV4_MIN_LEN + len);
    let udp = packet.len();
    packet.resize(udp + 8, 0);
    packet[udp..udp + 2].copy_from_slice(&src.port().to_be_bytes());
    packet[udp + 2..udp + 4].copy_from_slice(&dst.port().to_be_bytes());
    packet[udp + 4..udp + 6].copy_from_slice(&(len as u16).to_be_bytes());
    packet.extend_from_slice(data);
    let mut sum = transport_sum(*src.ip(), *dst.ip(), UDP, &packet[udp..]);
    if sum == 0 {
        sum = u16::MAX;
    }
    packet[udp + 6..udp + 8].copy_from_slice(&sum.to_be_bytes());
    true
}

fn transport_checksum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, data: &[u8]) -> bool {
    transport_sum(src, dst, proto, data) == 0
}

fn transport_sum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, data: &[u8]) -> u16 {
    let mut sum = 0u32;
    add_words(&mut sum, &src.octets());
    add_words(&mut sum, &dst.octets());
    sum += u32::from(proto);
    sum += data.len() as u32;
    add_words(&mut sum, data);
    !fold(sum)
}
