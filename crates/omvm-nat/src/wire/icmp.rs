//! ICMP echo and error messages.

use super::*;
use crate::{ICMP, TCP};

/// Returns the identifier from a valid IPv4 echo request.
pub(crate) fn echo_request(data: &[u8]) -> Option<u16> {
    if data.len() < 8 || data[0] != 8 || data[1] != 0 || checksum(data) != 0 {
        return None;
    }
    be16(data, 4)
}

/// Encodes an already-checksummed ICMP echo reply in an Ethernet/IPv4 frame.
pub(crate) fn send_icmp(
    mac: Mac,
    src: Ipv4Addr,
    dst: Ipv4Addr,
    data: &[u8],
    packet: &mut Vec<u8>,
) -> bool {
    if data.len() < 8
        || data.len() > MAX_IP_PAYLOAD
        || data[0] != 0
        || data[1] != 0
        || checksum(data) != 0
    {
        return false;
    }
    ipv4_frame(packet, mac, src, dst, ICMP, IPV4_MIN_LEN + data.len());
    packet.extend_from_slice(data);
    true
}

pub(crate) fn echo(
    mac: Mac,
    gateway: Ipv4Addr,
    guest: Ipv4Addr,
    data: &[u8],
    packet: &mut Vec<u8>,
) -> bool {
    if data.len() > MAX_IP_PAYLOAD || echo_request(data).is_none() {
        return false;
    }
    ipv4_frame(packet, mac, gateway, guest, ICMP, IPV4_MIN_LEN + data.len());
    packet.extend_from_slice(data);
    let reply = &mut packet[ETH_LEN + IPV4_MIN_LEN..];
    reply[0] = 0;
    reply[2..4].fill(0);
    let sum = checksum(reply);
    reply[2..4].copy_from_slice(&sum.to_be_bytes());
    true
}

/// The datagram that an ICMP error quotes.
pub(crate) struct Quote<'a> {
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub protocol: u8,
    pub id: u16,
    pub ttl: u8,
    /// IP payload length of the quoted datagram.
    pub len: usize,
    /// Its leading IP payload bytes.
    pub data: &'a [u8],
}

impl Quote<'_> {
    pub(crate) fn of<'b>(src: Ipv4Addr, packet: &Packet<'b>) -> Quote<'b> {
        Quote {
            src,
            dst: packet.dst,
            protocol: packet.protocol,
            id: packet.id,
            ttl: packet.ttl,
            len: packet.payload.len(),
            data: packet.payload,
        }
    }
}

/// Encodes an ICMP error quoting as much of the datagram as fits in 576 bytes (RFC 1812
/// section 4.3.2.3).
pub(crate) fn icmp_error(
    mac: Mac,
    from: Ipv4Addr,
    to: Ipv4Addr,
    kind: [u8; 2],
    rest: [u8; 4],
    quote: &Quote<'_>,
    packet: &mut Vec<u8>,
) {
    let data = &quote.data[..quote.data.len().min(576 - 2 * IPV4_MIN_LEN - 8)];
    ipv4_frame(
        packet,
        mac,
        from,
        to,
        ICMP,
        2 * IPV4_MIN_LEN + 8 + data.len(),
    );
    let icmp = packet.len();
    packet.extend_from_slice(&kind);
    packet.extend_from_slice(&[0, 0]);
    packet.extend_from_slice(&rest);
    let inner = packet.len();
    packet.resize(inner + IPV4_MIN_LEN, 0);
    let ip = &mut packet[inner..];
    ip[0] = 0x45;
    ip[2..4]
        .copy_from_slice(&((IPV4_MIN_LEN + quote.len).min(u16::MAX.into()) as u16).to_be_bytes());
    ip[4..6].copy_from_slice(&quote.id.to_be_bytes());
    ip[8] = quote.ttl;
    ip[9] = quote.protocol;
    ip[12..16].copy_from_slice(&quote.src.octets());
    ip[16..20].copy_from_slice(&quote.dst.octets());
    set_ip_checksum(packet, inner);
    packet.extend_from_slice(data);
    let sum = checksum(&packet[icmp..]);
    packet[icmp + 2..icmp + 4].copy_from_slice(&sum.to_be_bytes());
}

/// A Destination Unreachable from the guest for a TCP segment: its code and the segment's
/// source address and first 8 bytes.
pub(crate) fn tcp_unreachable(data: &[u8]) -> Option<(u8, Ipv4Addr, [u8; 8])> {
    if data.len() < 8 + IPV4_MIN_LEN + 8 || data[0] != 3 || checksum(data) != 0 {
        return None;
    }
    let ip = &data[8..];
    let header_len = usize::from(ip[0] & 0x0f) * 4;
    if ip[0] >> 4 != 4 || header_len < IPV4_MIN_LEN || ip[9] != TCP {
        return None;
    }
    Some((
        data[1],
        Ipv4Addr::from(<[u8; 4]>::try_from(&ip[12..16]).ok()?),
        ip.get(header_len..header_len + 8)?.try_into().ok()?,
    ))
}
