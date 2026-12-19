//! Frame delivery to the guest: coalesce ACKs and retry queued frames in order.

use crate::{
    Flow, Network,
    tcp::{self, ACK, Reply},
    wire::{self, Quote},
};
use std::{
    collections::VecDeque,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::net::UnixDatagram,
};

const FRAME_BACKLOG: usize = 32;

pub(super) struct Output {
    pub(super) socket: UnixDatagram,
    net: Network,
    frame: Vec<u8>,
    pending: VecDeque<Vec<u8>>,
    deferred: Option<(Flow, Reply<'static>)>,
    next_id: u16,
}

impl Output {
    pub(super) fn new(socket: UnixDatagram, net: Network) -> Self {
        Self {
            socket,
            net,
            frame: Vec::new(),
            pending: VecDeque::new(),
            deferred: None,
            next_id: 0,
        }
    }

    /// Whether frames wait for the NIC to drain the socket.
    pub(super) fn backlogged(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Retries the queued frames in order. Returns whether the NIC took any.
    pub(super) fn flush(&mut self) -> bool {
        flush_frames(&self.socket, &mut self.pending)
    }

    pub(super) fn ack_pending(&self) -> bool {
        self.deferred.is_some()
    }

    pub(super) fn flush_ack(&mut self) {
        if let Some((flow, reply)) = self.deferred.take() {
            self.tcp(flow, reply);
        }
    }

    pub(super) fn batch_ack(&mut self, flow: Flow, reply: Reply<'_>, data: bool) {
        if data && reply.flags == ACK && reply.payload.is_empty() {
            // Only collapse strictly advancing ACKs; duplicate ACKs carry loss information.
            if !self.deferred.as_ref().is_some_and(|(prev_flow, prev)| {
                *prev_flow == flow && prev.seq == reply.seq && tcp::seq_after(reply.ack, prev.ack)
            }) {
                self.flush_ack();
            }
            self.deferred = Some((
                flow,
                Reply {
                    payload: &[],
                    ..reply
                },
            ));
        } else {
            self.flush_ack();
            self.tcp(flow, reply);
        }
    }

    pub(super) fn arp(&mut self, reply: &[u8]) {
        send_frame(&self.socket, reply, &mut self.pending);
    }

    pub(super) fn tcp(&mut self, flow: Flow, reply: Reply<'_>) {
        // A reply on this flow already carries the latest ACK.
        if reply.flags & ACK != 0 && self.deferred.as_ref().is_some_and(|(key, _)| *key == flow) {
            self.deferred = None;
        }
        let to = SocketAddrV4::new(self.net.guest, flow.guest);
        if wire::send_tcp(self.net.mac, flow.peer, to, reply, &mut self.frame) {
            self.emit();
        }
    }

    pub(super) fn udp(&mut self, flow: Flow, data: &[u8]) {
        let to = SocketAddrV4::new(self.net.guest, flow.guest);
        if wire::send_udp(self.net.mac, flow.peer, to, data, &mut self.frame) {
            self.emit();
        }
    }

    /// Forwards an echo reply that `from` sent.
    pub(super) fn echo_reply(&mut self, from: Ipv4Addr, reply: &[u8]) {
        if wire::send_icmp(self.net.mac, from, self.net.guest, reply, &mut self.frame) {
            self.emit();
        }
    }

    /// Answers an echo request to the gateway.
    pub(super) fn gateway_echo(&mut self, request: &[u8]) {
        let Network {
            mac,
            gateway,
            guest,
            ..
        } = self.net;
        if wire::echo(mac, gateway, guest, request, &mut self.frame) {
            self.emit();
        }
    }

    /// Sends an ICMP error to the guest from `from`, or from the gateway.
    pub(super) fn icmp_error(
        &mut self,
        from: Option<Ipv4Addr>,
        kind: [u8; 2],
        rest: [u8; 4],
        quote: &Quote<'_>,
    ) {
        let from = from.unwrap_or(self.net.gateway);
        wire::icmp_error(
            self.net.mac,
            from,
            self.net.guest,
            kind,
            rest,
            quote,
            &mut self.frame,
        );
        self.emit();
    }

    /// Sends the built frame, in fragments if it exceeds the MTU.
    fn emit(&mut self) {
        let mtu = usize::from(self.net.mtu);
        if self.frame.len() <= mtu + wire::ETH_LEN {
            send_frame(&self.socket, &self.frame, &mut self.pending);
        } else {
            self.next_id = self.next_id.wrapping_add(1);
            if let Some(frames) = wire::ip_fragments(&self.frame, self.next_id, mtu) {
                for fragment in frames {
                    send_frame(&self.socket, &fragment, &mut self.pending);
                }
            }
        }
    }
}

fn send_frame(frames: &UnixDatagram, frame: &[u8], pending: &mut VecDeque<Vec<u8>>) {
    // Preserve frame order when the VM briefly cannot drain the socket.
    if (!pending.is_empty() || send_frame_needs_retry(frames, frame))
        && pending.len() < FRAME_BACKLOG
    {
        pending.push_back(frame.to_vec());
    }
}

fn flush_frames(frames: &UnixDatagram, pending: &mut VecDeque<Vec<u8>>) -> bool {
    let queued = pending.len();
    while let Some(frame) = pending.front() {
        if send_frame_needs_retry(frames, frame) {
            break;
        }
        pending.pop_front();
    }
    pending.len() < queued
}

fn send_frame_needs_retry(frames: &UnixDatagram, frame: &[u8]) -> bool {
    // macOS reports a full peer queue as ENOBUFS.
    frames
        .send(frame)
        .is_err_and(|err| crate::sys::retryable(&err) || err.raw_os_error() == Some(libc::ENOBUFS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_ack_collapses_advancing_acks_but_keeps_duplicates() {
        let (frames, nic) = UnixDatagram::pair().unwrap();
        nic.set_nonblocking(true).unwrap();
        let net = Network {
            guest: Ipv4Addr::new(10, 0, 2, 15),
            gateway: Ipv4Addr::new(10, 0, 2, 2),
            mac: [2, 0, 0, 0, 0, 1],
            mtu: 1500,
        };
        let flow = Flow {
            peer: SocketAddrV4::new(net.gateway, 80),
            guest: 1234,
        };
        let mut out = Output::new(frames, net);
        for ack in [u32::MAX, 0, 0] {
            out.batch_ack(
                flow,
                Reply {
                    seq: 1,
                    ack,
                    flags: ACK,
                    window: 65535,
                    mss: None,
                    window_scale: None,
                    urgent: 0,
                    payload: &[],
                },
                true,
            );
        }
        out.flush_ack();
        let mut buf = [0; 1500];
        for _ in 0..2 {
            let n = nic.recv(&mut buf).unwrap();
            let (_, _, ack) = wire::tcp(net.gateway, net.guest, &buf[34..n]).unwrap();
            assert_eq!(ack.ack, 0);
        }
        assert_eq!(
            nic.recv(&mut buf).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn tcp_frames_wait_in_order_when_nic_is_full() {
        let (frames, nic) = UnixDatagram::pair().unwrap();
        frames.set_nonblocking(true).unwrap();
        nic.set_nonblocking(true).unwrap();
        // Within the largest datagram of macOS's default send buffer.
        let filler = [0; 1024];
        while frames.send(&filler).is_ok() {}

        let mut pending = VecDeque::new();
        send_frame(&frames, &filler, &mut pending);
        send_frame(&frames, b"next", &mut pending);
        assert_eq!(pending.len(), 2);

        let mut buf = [0; 4096];
        while nic.recv(&mut buf).is_ok() {}
        flush_frames(&frames, &mut pending);
        assert!(pending.is_empty());
        assert_eq!(nic.recv(&mut buf).unwrap(), filler.len());
        let n = nic.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"next");
    }
}
