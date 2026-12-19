//! Outbound IPv4 ICMP echo through the operating system's unprivileged ping socket, one
//! unconnected socket per guest identifier for every destination (RFC 5508 REQ-1).
use crate::sys;
use std::{
    io,
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, RawFd},
    time::Instant,
};

pub(crate) struct Ping {
    socket: std::fs::File,
    pub(crate) expires: Instant,
    path: Option<(u8, bool)>,
}

impl Ping {
    pub(crate) fn open(expires: Instant) -> io::Result<Self> {
        // SAFETY: socket() returns a new descriptor, owned by the File.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = unsafe { std::fs::File::from_raw_fd(fd) };
        sys::set_nonblocking(fd)?;
        super::host_error::watch(fd, true)?;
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
        sys::set_path(self.as_raw_fd(), &mut self.path, ttl, df)?;
        let address = sys::sockaddr(dst, 0);
        // SAFETY: the request and address outlive the call.
        let n = unsafe {
            libc::sendto(
                self.as_raw_fd(),
                request.as_ptr().cast(),
                request.len(),
                0,
                (&address as *const libc::sockaddr_in).cast(),
                size_of_val(&address) as libc::socklen_t,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Returns the sender and the reply rewritten for the guest, or `None` for a message
    /// that is not this socket's echo reply.
    pub(crate) fn receive<'a>(
        &self,
        guest_id: u16,
        buf: &'a mut [u8],
    ) -> io::Result<Option<(Ipv4Addr, &'a [u8])>> {
        // SAFETY: zeroed sockaddr_in is valid, and recvfrom writes within the given lengths.
        let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut from_len = size_of_val(&from) as libc::socklen_t;
        let n = unsafe {
            libc::recvfrom(
                self.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                (&mut from as *mut libc::sockaddr_in).cast(),
                &mut from_len,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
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
        Ok(Some((
            Ipv4Addr::from(from.sin_addr.s_addr.to_ne_bytes()),
            message,
        )))
    }
}

impl AsRawFd for Ping {
    fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}
