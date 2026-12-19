//! Guest segments: arrival processing and the receive window offered to the guest.

use super::{
    ACK, FIN, MAX_BUFFER, MAX_RECV_BUFFER, Phase, RST, Reply, SYN, Segment, Tcp, URG, WINDOW_SCALE,
    receive_mss, scale_window, segment_mss, seq_after, sequence_len,
};
use std::time::Instant;

impl Tcp {
    /// Segment arrival as in RFC 9293 section 3.10.7, with the RST and SYN checks of RFC 5961.
    pub(crate) fn input(
        &mut self,
        segment: Segment<'_>,
        now: Instant,
        mut send: impl FnMut(Reply<'_>),
    ) -> bool {
        match self.phase {
            Phase::Closed => return false,
            Phase::SynSent => return self.input_syn_sent(segment, now, &mut send),
            Phase::AwaitHost => {
                // No SYN-ACK has been sent; only the guest's abort matters.
                if segment.flags & RST != 0 && segment.seq == self.rcv_nxt {
                    self.phase = Phase::Closed;
                    return false;
                }
                return true;
            }
            Phase::AckWait if segment.flags & (SYN | ACK | RST) == SYN => {
                self.emit(self.iss, SYN | ACK, &[], &mut send);
                return true;
            }
            _ => {}
        }
        if !self.acceptable(segment) {
            if segment.flags & RST == 0 {
                self.emit_ack(&mut send);
            }
            return true;
        }
        if segment.flags & RST != 0 {
            if segment.seq == self.rcv_nxt {
                self.phase = Phase::Closed;
                return false;
            }
            self.emit_ack(&mut send);
            return true;
        }
        if segment.flags & SYN != 0 {
            self.emit_ack(&mut send);
            return true;
        }
        if segment.flags & ACK == 0 {
            return true;
        }
        if self.phase == Phase::AckWait {
            if segment.ack != self.snd_nxt {
                self.emit(segment.ack, RST, &[], &mut send);
                return true;
            }
            self.peer_window = scale_window(segment.window, self.peer_scale);
            self.snd_wl1 = segment.seq;
            self.snd_wl2 = segment.ack;
            self.establish(segment.ack, now, &mut send);
        } else if seq_after(segment.ack, self.snd_nxt) {
            self.emit_ack(&mut send);
            return true;
        }
        if matches!(self.phase, Phase::TimeWait(_)) {
            return true;
        }
        self.handle_established(segment, segment.seq, now, &mut send)
    }

    fn input_syn_sent(
        &mut self,
        segment: Segment<'_>,
        now: Instant,
        send: &mut impl FnMut(Reply<'_>),
    ) -> bool {
        let has_ack = segment.flags & ACK != 0;
        if has_ack && segment.ack != self.snd_nxt {
            if segment.flags & RST == 0 {
                self.emit(segment.ack, RST, &[], send);
            }
            return true;
        }
        if segment.flags & RST != 0 {
            if has_ack {
                self.phase = Phase::Closed;
                return false;
            }
            return true;
        }
        if segment.flags & SYN == 0 {
            return true;
        }
        self.rcv_nxt = segment.seq.wrapping_add(1);
        self.rcv_adv.set(self.rcv_nxt);
        self.snd_wl1 = segment.seq;
        self.snd_wl2 = segment.ack;
        self.mss = segment_mss(self.mtu, segment.mss);
        self.peer_scale = segment.window_scale;
        self.peer_window = usize::from(segment.window);
        if !has_ack {
            // Simultaneous open: answer with SYN-ACK and wait for the ACK.
            if let Some(flight) = self.flights.front_mut() {
                flight.flags |= ACK;
            }
            self.phase = Phase::AckWait;
            self.emit(self.iss, SYN | ACK, &[], send);
            return true;
        }
        self.establish(segment.ack, now, send);
        self.emit_ack(send);
        self.handle_established(segment, segment.seq.wrapping_add(1), now, send)
    }

    /// The sequence acceptability test of RFC 9293 section 3.10.7.4.
    fn acceptable(&self, segment: Segment<'_>) -> bool {
        let len = sequence_len(segment.flags, segment.payload.len());
        let window = self.receive_window() as u32;
        let in_window = |seq: u32| seq.wrapping_sub(self.rcv_nxt) < window;
        match (len, window) {
            (0, 0) => segment.seq == self.rcv_nxt,
            (0, _) => in_window(segment.seq),
            (_, 0) => false,
            _ => in_window(segment.seq) || in_window(segment.seq.wrapping_add(len - 1)),
        }
    }

    fn handle_established(
        &mut self,
        segment: Segment<'_>,
        seq: u32,
        now: Instant,
        send: &mut impl FnMut(Reply<'_>),
    ) -> bool {
        if let Some(dns) = &mut self.dns
            && (!segment.payload.is_empty() || segment.flags & FIN != 0)
        {
            dns.refresh(now);
        }
        if segment.flags & ACK != 0 {
            let duplicate = segment.ack == self.snd_una
                && segment.payload.is_empty()
                && segment.flags & (SYN | FIN) == 0
                && scale_window(segment.window, self.peer_scale) == self.peer_window
                && !self.flights.is_empty();
            self.update_window(segment);
            if duplicate {
                self.duplicate_ack(now, send);
            } else {
                self.acknowledge(segment.ack, now, send);
            }
        }

        if segment.flags & URG != 0 && segment.urgent != 0 && self.dns.is_none() {
            let last = seq.wrapping_add(u32::from(segment.urgent) - 1);
            let delivered = self.rcv_nxt.wrapping_sub(self.rx.len() as u32);
            if self.rx_urgent.is_none_or(|urgent| seq_after(last, urgent))
                && !seq_after(delivered, last)
            {
                self.rx_urgent = Some(last);
            }
        }
        let mut ack_needed = false;
        if !segment.payload.is_empty() {
            let overlap = self.rcv_nxt.wrapping_sub(seq) as usize;
            if overlap < segment.payload.len() && !seq_after(seq, self.rcv_nxt) {
                let new_data = &segment.payload[overlap..];
                let new_data = &new_data[..new_data.len().min(self.receive_window())];
                self.rcv_nxt = self.rcv_nxt.wrapping_add(new_data.len() as u32);
                if let Some(dns) = &mut self.dns {
                    // ACK buffered fragments so a full DNS frame can arrive before forwarding.
                    if !dns.receive_requests(new_data, &mut self.rx, &mut self.tx) {
                        self.reset_and_close(send);
                        return false;
                    }
                } else {
                    self.rx.extend(new_data);
                    if segment.flags & FIN == 0
                        && let Some((start, bytes)) = &self.ahead
                        && !seq_after(*start, self.rcv_nxt)
                    {
                        let overlap = self.rcv_nxt.wrapping_sub(*start) as usize;
                        if let Some(rest) = bytes.get(overlap..) {
                            self.rx.extend(rest);
                            self.rcv_nxt = self.rcv_nxt.wrapping_add(rest.len() as u32);
                        }
                        self.ahead = None;
                    }
                }
            } else if self.dns.is_none() && !self.peer_fin && seq_after(seq, self.rcv_nxt) {
                self.buffer_ahead(seq, segment.payload);
            }
            ack_needed = true;
        }
        if segment.flags & FIN != 0 {
            ack_needed = true;
            if seq.wrapping_add(segment.payload.len() as u32) == self.rcv_nxt {
                if self
                    .dns
                    .as_ref()
                    .is_some_and(|dns| !dns.requests.is_empty())
                {
                    self.reset_and_close(send);
                    return false;
                }
                self.ahead = None;
                self.peer_fin = true;
            }
        }
        self.flush_guest_data(ack_needed, now, send);
        if self.phase == Phase::Closed {
            return false;
        }
        self.send_data(now, send);
        self.send_persist_probe(now, send);
        self.finish_close(now);
        self.phase != Phase::Closed
    }

    // Keep one contiguous run beyond a gap, within the already advertised window.
    // Further gaps still require retransmission; only contiguous bytes are ACKed.
    fn buffer_ahead(&mut self, seq: u32, payload: &[u8]) {
        let room = self.rcv_adv.get().wrapping_sub(seq) as usize;
        let payload = &payload[..payload.len().min(room)];
        let (start, bytes) = self.ahead.get_or_insert_with(|| (seq, Vec::new()));
        if seq == start.wrapping_add(bytes.len() as u32) {
            bytes.extend_from_slice(payload);
        }
    }

    fn rx_capacity(&self) -> usize {
        if self.dns.is_some() {
            MAX_BUFFER
        } else {
            MAX_RECV_BUFFER
        }
    }

    fn rx_room(&self) -> usize {
        let queued = self.rx.len() + self.dns.as_ref().map_or(0, |dns| dns.requests.len());
        self.rx_capacity().saturating_sub(queued)
    }

    /// The part of the last advertised window that the guest has not used yet.
    pub(super) fn receive_window(&self) -> usize {
        let edge = self.rcv_adv.get();
        if seq_after(edge, self.rcv_nxt) {
            edge.wrapping_sub(self.rcv_nxt) as usize
        } else {
            0
        }
    }

    /// Receiver SWS avoidance (RFC 9293 section 3.8.6.2.2): open the window only by at
    /// least a segment or half the buffer, and never move its right edge left.
    pub(super) fn window_to_offer(&self) -> usize {
        let offered = self.receive_window();
        let room = self.rx_room();
        if room >= offered + (self.rx_capacity() / 2).min(receive_mss(self.mtu)) {
            room
        } else {
            offered
        }
    }

    pub(super) fn advertised_window(&self, flags: u8) -> u16 {
        let shift = if flags & SYN == 0 && self.peer_scale.is_some() {
            WINDOW_SCALE
        } else {
            0
        };
        // Round up so scaling cannot move the right edge left.
        let window = self
            .window_to_offer()
            .div_ceil(1 << shift)
            .min(usize::from(u16::MAX)) as u16;
        self.rcv_adv
            .set(self.rcv_nxt.wrapping_add(u32::from(window) << shift));
        window
    }
}
