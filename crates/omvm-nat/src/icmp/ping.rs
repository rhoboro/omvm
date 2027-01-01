//! Outbound IPv4 ICMP echo through the operating system's unprivileged ping socket, one
//! unconnected socket per guest identifier for every destination (RFC 5508 REQ-1).
use crate::sys;
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    os::fd::{AsFd, FromRawFd},
    time::Instant,
};

pub(crate) struct Ping {
    pub(crate) socket: UdpSocket,
    pub(crate) expires: Instant,
    path: Option<(u8, bool)>,
}

impl Ping {
    pub(crate) fn open(expires: Instant) -> io::Result<Self> {
        // SAFETY: socket takes no pointers.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new socket with no other owner.
        let socket = unsafe { UdpSocket::from_raw_fd(fd) };
        socket.set_nonblocking(true)?;
        super::host_error::watch(socket.as_fd(), true)?;
        Ok(Self {
            socket,
            expires,
            path: None,
        })
    }

    /// Sends a valid echo request with this TTL and DF bit.
    pub(crate) fn send(
        &mut self,
        dst: Ipv4Addr,
        request: &[u8],
        ttl: u8,
        df: bool,
    ) -> io::Result<()> {
        sys::set_path(self.socket.as_fd(), &mut self.path, ttl, df)?;
        self.socket.send_to(request, (dst, 0)).map(drop)
    }

    /// Returns the sender and the reply rewritten for the guest, or `None` for a message
    /// that is not this socket's echo reply.
    pub(crate) fn receive<'a>(
        &self,
        guest_id: u16,
        buf: &'a mut [u8],
    ) -> io::Result<Option<(Ipv4Addr, &'a [u8])>> {
        let (n, SocketAddr::V4(from)) = self.socket.recv_from(buf)? else {
            return Ok(None);
        };
        // macOS includes the IPv4 header and can deliver other ICMP messages.
        let start = if cfg!(target_os = "macos") {
            usize::from(buf[0] & 0x0f) * 4
        } else {
            0
        };
        let Some(message) = buf.get_mut(start..n) else {
            return Ok(None);
        };
        if message.len() < 8
            || message[0] != 0
            || message[1] != 0
            || (cfg!(target_os = "macos") && message[4..6] != guest_id.to_be_bytes())
        {
            return Ok(None);
        }
        message[4..6].copy_from_slice(&guest_id.to_be_bytes());
        message[2..4].fill(0);
        let checksum = crate::wire::checksum(message);
        message[2..4].copy_from_slice(&checksum.to_be_bytes());
        Ok(Some((*from.ip(), message)))
    }
}
