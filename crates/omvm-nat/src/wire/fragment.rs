//! IPv4 reassembly of guest datagrams and fragmentation of the NAT's.

use super::*;
use std::time::{Duration, Instant};

const REASSEMBLY_SLOTS: usize = 16;
const REASSEMBLY_BLOCKS: usize = MAX_IP_PAYLOAD.div_ceil(8);
const REASSEMBLY_BITMAP_WORDS: usize = REASSEMBLY_BLOCKS.div_ceil(u64::BITS as usize);
const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(crate) struct Reassembled {
    pub dst: Ipv4Addr,
    pub protocol: u8,
    pub id: u16,
    pub ttl: u8,
    pub payload: Vec<u8>,
}

impl Reassembled {
    pub(crate) fn packet(&self) -> Packet<'_> {
        Packet {
            dst: self.dst,
            protocol: self.protocol,
            id: self.id,
            ttl: self.ttl,
            df: false,
            offset: 0,
            more: false,
            payload: &self.payload,
        }
    }
}

struct Assembly {
    dst: Ipv4Addr,
    protocol: u8,
    id: u16,
    ttl: u8,
    updated: Instant,
    final_len: Option<usize>,
    payload: Vec<u8>,
    received: usize,
    covered: [u64; REASSEMBLY_BITMAP_WORDS],
}

/// Bounded IPv4 reassembly cache. Overlapping or inconsistent fragments discard
/// their entire datagram; incomplete datagrams expire after 30 seconds.
#[derive(Default)]
pub(crate) struct Reassembler {
    entries: Vec<Assembly>,
}

impl Reassembler {
    pub(crate) fn push(&mut self, packet: Packet<'_>, now: Instant) -> Option<Reassembled> {
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.updated) < REASSEMBLY_TIMEOUT);
        let end = packet.offset.checked_add(packet.payload.len())?;
        if packet.payload.is_empty()
            || end > MAX_IP_PAYLOAD
            || (packet.more && !packet.payload.len().is_multiple_of(8))
        {
            return None;
        }
        let key = (packet.dst, packet.protocol, packet.id);
        let pos = self
            .entries
            .iter()
            .position(|e| (e.dst, e.protocol, e.id) == key);
        let idx = match pos {
            Some(i) => i,
            None => {
                if self.entries.len() >= REASSEMBLY_SLOTS {
                    let oldest = self
                        .entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.updated)?
                        .0;
                    self.entries.remove(oldest);
                }
                self.entries.push(Assembly {
                    dst: packet.dst,
                    protocol: packet.protocol,
                    id: packet.id,
                    ttl: packet.ttl,
                    updated: now,
                    final_len: None,
                    payload: Vec::new(),
                    received: 0,
                    covered: [0; REASSEMBLY_BITMAP_WORDS],
                });
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[idx];
        let first_block = packet.offset / 8;
        let last_block = (end - 1) / 8;
        if (!packet.more && entry.final_len.is_some_and(|len| len != end))
            || entry
                .final_len
                .is_some_and(|len| end > len || (packet.more && end >= len))
            || (!packet.more && entry.payload.len() > end)
            || (first_block..=last_block).any(|block| {
                entry.covered[block / u64::BITS as usize] & (1 << (block % u64::BITS as usize)) != 0
            })
        {
            self.entries.remove(idx);
            return None;
        }
        if !packet.more {
            entry.final_len = Some(end);
        }
        if packet.offset == 0 {
            entry.ttl = packet.ttl;
        }
        entry.updated = now;
        entry.received += packet.payload.len();
        entry.payload.resize(entry.payload.len().max(end), 0);
        entry.payload[packet.offset..end].copy_from_slice(packet.payload);
        for block in first_block..=last_block {
            entry.covered[block / u64::BITS as usize] |= 1 << (block % u64::BITS as usize);
        }
        let final_len = entry.final_len?;
        if entry.received != final_len {
            return None;
        }
        let mut entry = self.entries.remove(idx);
        entry.payload.truncate(final_len);
        Some(Reassembled {
            dst: entry.dst,
            protocol: entry.protocol,
            id: entry.id,
            ttl: entry.ttl,
            payload: entry.payload,
        })
    }
}

/// Splits an unfragmented Ethernet/IPv4 frame into Ethernet frames no larger than
/// `mtu` bytes of IPv4 packet data. Only generated IPv4 headers without options
/// are accepted; each returned fragment has a recalculated header checksum.
pub(crate) fn ip_fragments(frame: &[u8], id: u16, mtu: usize) -> Option<Vec<Vec<u8>>> {
    if frame.len() < ETH_LEN + IPV4_MIN_LEN
        || be16(frame, 12)? != 0x0800
        || mtu < IPV4_MIN_LEN + 8
        || mtu > u16::MAX as usize
    {
        return None;
    }
    let ip = &frame[ETH_LEN..];
    if ip[0] != 0x45 {
        return None;
    }
    let total_len = usize::from(be16(ip, 2)?);
    let flags_offset = be16(ip, 6)?;
    if total_len < IPV4_MIN_LEN
        || total_len > ip.len()
        || checksum(&ip[..IPV4_MIN_LEN]) != 0
        || flags_offset & 0x3fff != 0
        || flags_offset & 0x8000 != 0
    {
        return None;
    }
    let payload = &ip[IPV4_MIN_LEN..total_len];
    if total_len <= mtu {
        let mut single = frame[..ETH_LEN + total_len].to_vec();
        single[ETH_LEN + 4..ETH_LEN + 6].copy_from_slice(&id.to_be_bytes());
        set_ip_checksum(&mut single, ETH_LEN);
        return Some(vec![single]);
    }
    if flags_offset & 0x4000 != 0 {
        return None;
    }
    let chunk = ((mtu - IPV4_MIN_LEN) / 8) * 8;
    let mut frames = Vec::new();
    for (index, part) in payload.chunks(chunk).enumerate() {
        let offset = index * chunk;
        let more = offset + part.len() < payload.len();
        let mut fragment = frame[..ETH_LEN + IPV4_MIN_LEN].to_vec();
        fragment[ETH_LEN + 2..ETH_LEN + 4]
            .copy_from_slice(&((IPV4_MIN_LEN + part.len()) as u16).to_be_bytes());
        fragment[ETH_LEN + 4..ETH_LEN + 6].copy_from_slice(&id.to_be_bytes());
        let frag_offset = (offset / 8) as u16 | if more { 0x2000 } else { 0 };
        fragment[ETH_LEN + 6..ETH_LEN + 8].copy_from_slice(&frag_offset.to_be_bytes());
        fragment.extend_from_slice(part);
        set_ip_checksum(&mut fragment, ETH_LEN);
        frames.push(fragment);
    }
    Some(frames)
}
