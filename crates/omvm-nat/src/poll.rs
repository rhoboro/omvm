//! One NAT event loop: collect interests, wait, then service host sockets before the guest.
use crate::{BATCH, Flow, Nat, dns::QueryKey};
use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    time::{Duration, Instant},
};

/// While datagrams are left unread, wakes the NAT at least this often to retry queued frames.
const FRAME_RETRY: Duration = Duration::from_millis(1);
const MACOS: bool = cfg!(target_os = "macos");
/// On macOS, POLLOUT on a datagram socket does not reflect the peer's queue: retry
/// after this pause, as libkrun does in the other direction, doubling it up to
/// MACOS_FRAME_RETRY_MAX while the guest takes no frame.
const MACOS_FRAME_RETRY: Duration = Duration::from_micros(50);
const MACOS_FRAME_RETRY_MAX: Duration = Duration::from_millis(10);
const NIC_WRITABLE: libc::c_short = if MACOS { 0 } else { libc::POLLOUT };

#[derive(Clone, Copy)]
enum Event {
    TcpListener(usize),
    UdpListener(usize),
    Tcp(Flow, Option<Instant>),
    Udp(u16),
    DnsUdp(QueryKey),
    Ping(u16),
}

impl Nat {
    // Refreshing a mapping can only postpone expiry. An early wakeup is harmless.
    pub(crate) fn track_idle(&mut self, expires: Instant) {
        self.idle_deadline = Some(self.idle_deadline.map_or(expires, |t| t.min(expires)));
    }

    pub(crate) fn expire_idle(&mut self, now: Instant) {
        let mut next: Option<Instant> = None;
        let mut keep = |expires| {
            if expires <= now {
                return false;
            }
            next = Some(next.map_or(expires, |t| t.min(expires)));
            true
        };
        self.udp.retain(|_, flow| keep(flow.expires));
        self.pings.retain(|_, flow| keep(flow.expires));
        self.udp_forwards.retain(keep);
        self.idle_deadline = next;
    }

    /// Run until the worker closes its lifetime pipe. Dropping `self` closes every host socket.
    pub fn run(mut self, lifetime: BorrowedFd<'_>) -> io::Result<()> {
        let mut packet = vec![0; u16::MAX as usize + crate::wire::ETH_LEN];
        let mut fds = Vec::new();
        let mut events = Vec::new();
        let mut macos_retry = MACOS_FRAME_RETRY;
        loop {
            fds.clear();
            events.clear();
            fds.extend([
                pollfd(Some(lifetime), libc::POLLIN),
                pollfd(
                    Some(self.out.socket.as_fd()),
                    libc::POLLIN
                        | if self.out.backlogged() {
                            NIC_WRITABLE
                        } else {
                            0
                        },
                ),
            ]);
            let dns_deadline = self.dns_udp.deadline();

            let tcp_deadline = self.host_interests(|event, fd, interest| {
                events.push(event);
                fds.push(pollfd(fd, interest));
            });
            let retry =
                self.out
                    .backlogged()
                    .then_some(if MACOS { macos_retry } else { FRAME_RETRY });
            // Allow one poll for a small request's ACK to ride on the response.
            let ack = self.out.ack_pending().then_some(Duration::from_millis(1));
            let deadline = [
                dns_deadline,
                self.idle_deadline,
                self.time_wait.deadline(),
                tcp_deadline,
                retry.map(|d| Instant::now() + d),
                ack.map(|d| Instant::now() + d),
            ]
            .into_iter()
            .flatten()
            .min();
            if let Err(e) = wait(&mut fds, deadline, retry) {
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if fds[0].revents != 0
                || fds[1].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
            {
                return Ok(());
            }
            let took = self.out.flush();
            if MACOS {
                macos_retry = if took || !self.out.backlogged() {
                    MACOS_FRAME_RETRY
                } else {
                    (macos_retry * 2).min(MACOS_FRAME_RETRY_MAX)
                };
            }
            let now = Instant::now();
            // Consume host readiness before reading guest frames, which can create or replace flows.
            self.host_events(&events, &fds[2..], &mut packet, now);
            self.out.flush_ack();
            if fds[1].revents & libc::POLLIN != 0 {
                self.receive_frames(&mut packet, now)?;
            }
            if self.idle_deadline.is_some_and(|deadline| now >= deadline) {
                self.expire_idle(now);
            }
            if dns_deadline.is_some_and(|deadline| now >= deadline) {
                self.dns_udp.tick(now);
            }
            self.time_wait.expire(now);
        }
    }

    fn host_interests(
        &self,
        mut add: impl FnMut(Event, Option<BorrowedFd<'_>>, libc::c_short),
    ) -> Option<Instant> {
        let backlogged = self.out.backlogged();
        let mut deadline: Option<Instant> = None;
        for (&key, tcp) in self.tcp.iter() {
            let timer = tcp.deadline();
            if let Some(timer) = timer {
                deadline = Some(deadline.map_or(timer, |previous| previous.min(timer)));
            }
            let mut interest = tcp.events();
            // Leave stream data in host sockets until the NIC takes the queued frames.
            if backlogged {
                interest &= !(libc::POLLIN | libc::POLLPRI);
            }
            if interest != 0 || timer.is_some() {
                let fd = tcp.host_fd().filter(|_| interest != 0);
                add(Event::Tcp(key, timer), fd, interest);
            }
        }
        for (i, fwd) in self.tcp_listeners.iter().enumerate() {
            add(
                Event::TcpListener(i),
                Some(fwd.socket.as_fd()),
                libc::POLLIN,
            );
        }
        // Leave datagrams in host socket buffers until the NIC takes the queued frames.
        if !backlogged {
            for (i, fwd) in self.udp_listeners.iter().enumerate() {
                add(
                    Event::UdpListener(i),
                    Some(fwd.socket.as_fd()),
                    libc::POLLIN,
                );
            }
            for (&port, udp) in &self.udp {
                add(Event::Udp(port), Some(udp.socket.as_fd()), libc::POLLIN);
            }
            for (&id, ping) in &self.pings {
                add(Event::Ping(id), Some(ping.socket.as_fd()), libc::POLLIN);
            }
            for (key, fd) in self.dns_udp.sockets() {
                add(Event::DnsUdp(key), Some(fd), libc::POLLIN);
            }
        }
        deadline
    }

    fn host_events(
        &mut self,
        events: &[Event],
        fds: &[libc::pollfd],
        packet: &mut [u8],
        now: Instant,
    ) {
        for (&event, fd) in events.iter().zip(fds) {
            let revents = fd.revents;
            match event {
                Event::Tcp(flow, timer) if revents != 0 || timer.is_some_and(|t| t <= now) => {
                    self.poll_tcp(flow, revents, packet, now)
                }
                Event::TcpListener(index) if revents & libc::POLLIN != 0 => {
                    self.accept_tcp(index, now)
                }
                Event::UdpListener(index) if revents & libc::POLLIN != 0 => {
                    self.forward_udp(index, now, packet)
                }
                Event::Udp(port) if revents != 0 => self.receive_udp(port, revents, now, packet),
                Event::DnsUdp(key) if revents != 0 => self.receive_dns_reply(key, now, packet),
                Event::Ping(id) if revents != 0 => self.receive_ping(id, revents, packet),
                _ => {}
            }
        }
    }

    fn receive_frames(&mut self, packet: &mut [u8], now: Instant) -> io::Result<()> {
        let mut received = 0;
        for _ in 0..BATCH {
            match self.out.socket.recv(packet) {
                Ok(n) => {
                    received += n;
                    self.input(&packet[..n], now);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if received >= 1500 {
            self.out.flush_ack();
        }
        Ok(())
    }
}

/// poll skips an entry without a descriptor.
fn pollfd(fd: Option<BorrowedFd<'_>>, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: fd.map_or(-1, |fd| fd.as_raw_fd()),
        events,
        revents: 0,
    }
}

fn wait(
    fds: &mut [libc::pollfd],
    deadline: Option<Instant>,
    retry: Option<Duration>,
) -> io::Result<()> {
    // poll waits in whole milliseconds, so shorter retries sleep instead.
    let sleep = retry.filter(|d| *d < Duration::from_millis(1));
    let timeout = if sleep.is_some() {
        0
    } else {
        deadline.map_or(-1, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_nanos()
                .div_ceil(1_000_000)
                .min(i32::MAX as u128) as i32
        })
    };
    // SAFETY: poll can read and update every initialized entry in fds.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    if ready == 0
        && let Some(delay) = sleep
    {
        std::thread::sleep(delay);
    }
    Ok(())
}
