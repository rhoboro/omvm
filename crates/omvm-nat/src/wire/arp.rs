//! ARP replies for the gateway.

use super::*;

/// Replies to a valid ARP request from `guest` for another host address of its /24, so that
/// the NAT also forwards to host networks that overlap the subnet (RFC 4787 REQ-7).
pub(crate) fn arp(src_frame: &[u8], guest: Ipv4Addr) -> Option<[u8; 42]> {
    if src_frame.len() < 42 || be16(src_frame, 12)? != 0x0806 {
        return None;
    }
    let eth_src: Mac = src_frame.get(6..12)?.try_into().ok()?;
    let eth_dst: Mac = src_frame.get(0..6)?.try_into().ok()?;
    if eth_src[0] & 1 != 0 || eth_src == [0; 6] || (eth_dst != [0xff; 6] && eth_dst != GATEWAY_MAC)
    {
        return None;
    }
    let arp = &src_frame[ETH_LEN..42];
    if be16(arp, 0)? != 1
        || be16(arp, 2)? != 0x0800
        || arp[4] != 6
        || arp[5] != 4
        || be16(arp, 6)? != 1
        || arp[8..14] != eth_src
        || arp[14..18] != guest.octets()
        || arp[24..27] != guest.octets()[..3]
        || matches!(arp[27], 0 | 255)
        || arp[27] == guest.octets()[3]
    {
        return None;
    }

    let mut out = [0; 42];
    out[..6].copy_from_slice(&eth_src);
    out[6..12].copy_from_slice(&GATEWAY_MAC);
    out[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    out[14..16].copy_from_slice(&1u16.to_be_bytes());
    out[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
    out[18] = 6;
    out[19] = 4;
    out[20..22].copy_from_slice(&2u16.to_be_bytes());
    out[22..28].copy_from_slice(&GATEWAY_MAC);
    out[28..32].copy_from_slice(&arp[24..28]);
    out[32..38].copy_from_slice(&eth_src);
    out[38..42].copy_from_slice(&guest.octets());
    Some(out)
}
