//! Guest segments: arrival processing and the receive window offered to the guest.

use super::{
    ACK, FIN, Input, MAX_BUFFER, MAX_RECV_BUFFER, Phase, RST, SYN, Segment, Tcp, URG, WINDOW_SCALE,
    receive_mss, scale_window, seq_after, sequence_len,
};
use std::time::Instant;

impl Tcp {
    /// Segment arrival as in RFC 9293 section 3.10.7, with the RST and SYN checks of RFC 5961.
    pub fn input<'a>(&mut self, segment: Segment<'a>, now: Instant) -> Input<'a> {
        self.assert_output_drained();
        match self.phase {
            Phase::Closed => return Input::Closed,
            Phase::SynSent => return self.input_syn_sent(segment, now),
            Phase::AwaitHost => {
                // No SYN-ACK has been sent; only the guest's abort matters.
                if segment.flags & RST != 0 && segment.seq == self.rcv_nxt {
                    self.phase = Phase::Closed;
                    return Input::Closed;
                }
                return Input::Handled;
            }
            Phase::AckWait if segment.flags & (SYN | ACK | RST) == SYN => {
                self.emit(self.iss, SYN | ACK);
                return Input::Handled;
            }
            _ => {}
        }
        if !self.acceptable(segment) {
            if segment.flags & RST == 0 {
                self.emit_ack();
            }
            return Input::Handled;
        }
        if segment.flags & RST != 0 && segment.seq == self.rcv_nxt {
            self.phase = Phase::Closed;
            return Input::Closed;
        }
        if segment.flags & (RST | SYN) != 0 {
            self.emit_ack();
            return Input::Handled;
        }
        if segment.flags & ACK == 0 {
            return Input::Handled;
        }
        if self.phase == Phase::AckWait {
            if segment.ack != self.snd_nxt {
                self.emit(segment.ack, RST);
                return Input::Handled;
            }
            self.peer_window = scale_window(segment.window, self.peer_scale);
            self.snd_wl1 = segment.seq;
            self.snd_wl2 = segment.ack;
            self.establish(segment.ack, now);
        } else if seq_after(segment.ack, self.snd_nxt) {
            self.emit_ack();
            return Input::Handled;
        }
        if matches!(self.phase, Phase::TimeWait(_)) {
            return Input::Handled;
        }
        self.handle_established(segment, segment.seq, now)
    }

    fn input_syn_sent<'a>(&mut self, segment: Segment<'a>, now: Instant) -> Input<'a> {
        let has_ack = segment.flags & ACK != 0;
        if has_ack && segment.ack != self.snd_nxt {
            if segment.flags & RST == 0 {
                self.emit(segment.ack, RST);
            }
            return Input::Handled;
        }
        if segment.flags & RST != 0 {
            if has_ack {
                self.phase = Phase::Closed;
                return Input::Closed;
            }
            return Input::Handled;
        }
        if segment.flags & SYN == 0 {
            return Input::Handled;
        }
        self.receive_syn(segment);
        if !has_ack {
            // Simultaneous open: answer with SYN-ACK and wait for the ACK.
            if let Some(flight) = self.flights.front_mut() {
                flight.flags |= ACK;
            }
            self.phase = Phase::AckWait;
            self.emit(self.iss, SYN | ACK);
            return Input::Handled;
        }
        self.establish(segment.ack, now);
        self.emit_ack();
        self.handle_established(segment, segment.seq.wrapping_add(1), now)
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

    fn handle_established<'a>(
        &mut self,
        segment: Segment<'a>,
        seq: u32,
        now: Instant,
    ) -> Input<'a> {
        let ack_needed = segment.has_data_or_fin();
        let mut framed = &[][..];
        let duplicate = segment.ack == self.snd_una
            && !ack_needed
            && segment.flags & SYN == 0
            && scale_window(segment.window, self.peer_scale) == self.peer_window
            && !self.flights.is_empty();
        self.update_window(segment);
        if duplicate {
            self.duplicate_ack(now);
        } else {
            self.acknowledge(segment.ack, now);
        }

        if segment.flags & URG != 0 && segment.urgent != 0 && !self.framed {
            let last = seq.wrapping_add(u32::from(segment.urgent) - 1);
            let delivered = self.rcv_nxt.wrapping_sub(self.rx.len() as u32);
            if self.rx_urgent.is_none_or(|urgent| seq_after(last, urgent))
                && !seq_after(delivered, last)
            {
                self.rx_urgent = Some(last);
            }
        }

        if !segment.payload.is_empty() && !self.peer_fin {
            let overlap = self.rcv_nxt.wrapping_sub(seq) as usize;
            if overlap < segment.payload.len() && !seq_after(seq, self.rcv_nxt) {
                let new_data = &segment.payload[overlap..];
                let new_data = &new_data[..new_data.len().min(self.receive_window())];
                self.rcv_nxt = self.rcv_nxt.wrapping_add(new_data.len() as u32);
                if self.framed {
                    framed = new_data;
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
            } else if !self.framed && seq_after(seq, self.rcv_nxt) {
                self.buffer_ahead(seq, segment.payload);
            }
        }
        if segment.flags & FIN != 0
            && seq.wrapping_add(segment.payload.len() as u32) == self.rcv_nxt
        {
            self.ahead = None;
            self.peer_fin = true;
        }
        self.ack_pending |= ack_needed;
        Input::Flush { framed }
    }

    // Keep one contiguous run beyond a gap, within the already advertised window.
    // Further gaps still require retransmission; only contiguous bytes are ACKed.
    fn buffer_ahead(&mut self, seq: u32, payload: &[u8]) {
        let room = self.rcv_adv.wrapping_sub(seq) as usize;
        let payload = &payload[..payload.len().min(room)];
        let (start, bytes) = self.ahead.get_or_insert_with(|| (seq, Vec::new()));
        if seq == start.wrapping_add(bytes.len() as u32) {
            bytes.extend_from_slice(payload);
        }
    }

    fn rx_capacity(&self) -> usize {
        if self.framed {
            MAX_BUFFER
        } else {
            MAX_RECV_BUFFER
        }
    }

    fn rx_room(&self) -> usize {
        let queued = self.rx.len() + self.reserved;
        self.rx_capacity().saturating_sub(queued)
    }

    /// The part of the last advertised window that the guest has not used yet.
    pub(super) fn receive_window(&self) -> usize {
        let edge = self.rcv_adv;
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

    pub(super) fn advertised_window(&mut self, flags: u8) -> u16 {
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
        self.rcv_adv = self.rcv_nxt.wrapping_add(u32::from(window) << shift);
        window
    }
}
