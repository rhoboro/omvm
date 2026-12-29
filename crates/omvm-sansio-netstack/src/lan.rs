//! Ethernet admission checks for the private network switch.
use crate::wire::{ETH_LEN, Mac};

/// The guest may transmit only from its assigned MAC and ARP address.
pub fn destination(frame: &[u8], mac: Mac) -> Option<Mac> {
    if source(frame)? != mac || claims_other_address(frame, mac) {
        return None;
    }
    frame.first_chunk().copied()
}

pub fn source(frame: &[u8]) -> Option<Mac> {
    let header = frame.get(..ETH_LEN)?;
    header[6..12].try_into().ok()
}

/// Whether `frame` is an ARP packet whose sender is not the NIC with `mac` at the address
/// that its MAC address contains. A sender without an address yet, as in a probe for a
/// duplicate, is fine.
fn claims_other_address(frame: &[u8], mac: Mac) -> bool {
    let mut packet = &frame[12..];
    // Linux takes a frame with VLAN tag 0 as untagged.
    while let [0x81, 0x00, _, _, inner @ ..] | [0x88, 0xa8, _, _, inner @ ..] = packet {
        packet = inner;
    }
    let [0x08, 0x06, arp @ ..] = packet else {
        return false;
    };
    let Some(sender) = arp.get(8..18) else {
        return true;
    };
    sender[..6] != mac || (sender[6..] != mac[2..] && sender[6..] != [0; 4])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn arp_may_only_claim_the_nics_own_address() {
        let ip = Ipv4Addr::new(172, 16, 0, 2);
        let mac = [2, 0, 172, 16, 0, 2];
        let other = Ipv4Addr::new(172, 16, 0, 3);
        let frame = |ethertype: &[u8], sender: Mac, ip: Ipv4Addr| {
            let mut frame = vec![0xff; 6];
            frame.extend(mac);
            frame.extend(ethertype);
            frame.extend([0, 1, 8, 0, 6, 4, 0, 1]);
            frame.extend(sender);
            frame.extend(ip.octets());
            frame.extend([0; 10]);
            frame
        };
        const ARP: &[u8] = &[8, 6];
        assert!(!claims_other_address(&frame(ARP, mac, ip), mac));
        let probe = frame(ARP, mac, Ipv4Addr::UNSPECIFIED);
        assert!(!claims_other_address(&probe, mac));
        assert!(!claims_other_address(&frame(&[8, 0], mac, other), mac));
        for spoofed in [
            frame(ARP, mac, other),
            frame(ARP, [2, 0, 172, 16, 0, 3], ip),
            frame(&[0x81, 0, 0, 0, 8, 6], mac, other),
            frame(ARP, mac, ip)[..24].to_vec(),
        ] {
            assert!(claims_other_address(&spoofed, mac));
        }
    }

    #[test]
    fn only_complete_headers_from_the_assigned_nic_are_admitted() {
        let mac = [2, 0, 172, 16, 0, 2];
        let mut frame = [0xff; ETH_LEN];
        frame[6..12].copy_from_slice(&mac);
        assert_eq!(destination(&frame, mac), Some([0xff; 6]));
        assert_eq!(destination(&frame[..ETH_LEN - 1], mac), None);
        frame[11] += 1;
        assert_eq!(destination(&frame, mac), None);
    }
}
