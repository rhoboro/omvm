//! Checked Ethernet, ARP, IPv4, and transport packet encoding/decoding.

mod arp;
mod fragment;
mod icmp;
#[cfg(test)]
mod tests;
mod transport;

pub(crate) use arp::arp;
pub(crate) use fragment::{Reassembler, ip_fragments};
pub(crate) use icmp::{Quote, echo, echo_request, icmp_error, send_icmp, tcp_unreachable};
use std::net::Ipv4Addr;
pub(crate) use transport::{send_tcp, send_udp, tcp, udp};

pub(crate) type Mac = [u8; 6];

/// Stable, locally administered address used for the virtual gateway.
pub(crate) const GATEWAY_MAC: Mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];

pub(crate) const ETH_LEN: usize = 14;
const IPV4_MIN_LEN: usize = 20;
const MAX_IP_PAYLOAD: usize = u16::MAX as usize - IPV4_MIN_LEN;
pub(crate) const MAX_UDP_PAYLOAD: usize = MAX_IP_PAYLOAD - 8;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Packet<'a> {
    pub dst: Ipv4Addr,
    pub protocol: u8,
    pub id: u16,
    pub ttl: u8,
    pub df: bool,
    /// Fragment offset, in bytes.
    pub offset: usize,
    pub more: bool,
    pub payload: &'a [u8],
}

/// Parses Ethernet + IPv4 from the guest. IPv4 checksum and framing are checked.
pub(crate) fn parse(frame: &[u8], guest: Ipv4Addr) -> Option<Packet<'_>> {
    if frame.len() < ETH_LEN + IPV4_MIN_LEN
        || be16(frame, 12)? != 0x0800
        || frame.get(..6)? != GATEWAY_MAC
    {
        return None;
    }
    let mac: Mac = frame.get(6..12)?.try_into().ok()?;
    if mac[0] & 1 != 0 || mac == [0; 6] {
        return None;
    }
    let ip = &frame[ETH_LEN..];
    if ip[0] >> 4 != 4 {
        return None;
    }
    let header_len = usize::from(ip[0] & 0x0f) * 4;
    if header_len < IPV4_MIN_LEN || ip.len() < header_len {
        return None;
    }
    let total_len = usize::from(be16(ip, 2)?);
    if total_len < header_len || total_len > ip.len() || checksum(&ip[..header_len]) != 0 {
        return None;
    }
    let src = Ipv4Addr::from(<[u8; 4]>::try_from(&ip[12..16]).ok()?);
    if src != guest {
        return None;
    }
    let flags_offset = be16(ip, 6)?;
    if flags_offset & 0x8000 != 0 {
        return None;
    }
    let more = flags_offset & 0x2000 != 0;
    let df = flags_offset & 0x4000 != 0;
    let offset = usize::from(flags_offset & 0x1fff) * 8;
    let payload = &ip[header_len..total_len];
    if (more && (payload.is_empty() || !payload.len().is_multiple_of(8)))
        || (df && (more || offset != 0))
        || offset.checked_add(payload.len())? > MAX_IP_PAYLOAD
    {
        return None;
    }
    Some(Packet {
        dst: Ipv4Addr::from(<[u8; 4]>::try_from(&ip[16..20]).ok()?),
        protocol: ip[9],
        id: be16(ip, 4)?,
        ttl: ip[8],
        df,
        offset,
        more,
        payload,
    })
}

fn ipv4_frame(packet: &mut Vec<u8>, mac: Mac, src: Ipv4Addr, dst: Ipv4Addr, proto: u8, len: usize) {
    packet.clear();
    packet.extend_from_slice(&mac);
    packet.extend_from_slice(&GATEWAY_MAC);
    packet.extend_from_slice(&0x0800u16.to_be_bytes());
    packet.resize(ETH_LEN + IPV4_MIN_LEN, 0);
    let out = &mut packet[ETH_LEN..];
    out[0] = 0x45;
    out[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    out[8] = 64;
    out[9] = proto;
    out[12..16].copy_from_slice(&src.octets());
    out[16..20].copy_from_slice(&dst.octets());
    set_ip_checksum(packet, ETH_LEN);
}

fn set_ip_checksum(frame: &mut [u8], ip: usize) {
    frame[ip + 10..ip + 12].fill(0);
    let sum = checksum(&frame[ip..ip + IPV4_MIN_LEN]);
    frame[ip + 10..ip + 12].copy_from_slice(&sum.to_be_bytes());
}

pub(crate) fn checksum(data: &[u8]) -> u16 {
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

#[cfg(test)]
#[test]
fn wide_checksum_matches_network_order_word_sum() {
    let mut data: Vec<_> = (0..u16::MAX as usize).map(|i| (i * 37) as u8).collect();
    for len in [0, 1, 2, 3, 4, 5, 19, 20, 21, 1460, 1461, data.len()] {
        let bytes = &data[..len];
        let sum = bytes.chunks(2).fold(0u32, |sum, w| {
            sum + u32::from(u16::from_be_bytes([w[0], w.get(1).copied().unwrap_or(0)]))
        });
        assert_eq!(checksum(bytes), !fold(sum), "length {len}");
    }
    data.fill(0xff);
    assert_eq!(checksum(&data), 0x00ff);
}

fn fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

pub(crate) fn be16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

pub(crate) fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*data.get(at..)?.first_chunk()?))
}
