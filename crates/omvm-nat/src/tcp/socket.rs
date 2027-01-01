//! Nonblocking host socket setup and I/O, including platform-specific SIGPIPE handling.

use super::{Closed, MAX_BUFFER, Tcp, Upstream};
use crate::sys::retryable;
use std::{
    io, mem,
    net::{Shutdown, SocketAddr, TcpStream},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd},
    time::Instant,
};

const DNS_READ_BUDGET: usize = 64 * 1024;

pub(super) struct HostSocket {
    pub(super) stream: TcpStream,
    pub(super) connect: Connect,
}

#[derive(Clone, Copy)]
pub(super) enum Connect {
    Pending { deadline: Instant },
    Done,
    Failed { errno: i32 },
}

impl HostSocket {
    pub(super) fn connected(stream: TcpStream) -> Self {
        Self {
            stream,
            connect: Connect::Done,
        }
    }

    pub(super) fn connect(
        target: SocketAddr,
        local: Option<u16>,
        deadline: Instant,
    ) -> io::Result<Self> {
        Ok(Self {
            stream: nonblocking_connect(target, local)?,
            connect: Connect::Pending { deadline },
        })
    }

    pub(super) fn poll_connect(&mut self, events: libc::c_short, now: Instant) -> Connect {
        if let Connect::Pending { deadline } = self.connect {
            if now >= deadline {
                self.connect = Connect::Failed {
                    errno: libc::ETIMEDOUT,
                };
            } else if events & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) != 0 {
                self.connect = match self.stream.take_error() {
                    Ok(None) => Connect::Done,
                    Ok(Some(error)) | Err(error) => Connect::Failed {
                        errno: error.raw_os_error().unwrap_or(libc::EIO),
                    },
                };
            }
        }
        self.connect
    }

    pub(super) fn connect_deadline(&self) -> Option<Instant> {
        match self.connect {
            Connect::Pending { deadline } => Some(deadline),
            Connect::Done | Connect::Failed { .. } => None,
        }
    }

    pub(super) fn is_connected(&self) -> bool {
        matches!(self.connect, Connect::Done)
    }
}

impl Tcp {
    pub(super) fn flush_socket(&mut self) -> Result<(), Closed> {
        while let Some(host) = self.upstream.host().filter(|host| host.is_connected()) {
            let (bytes, urgent) = self.endpoint.received();
            if bytes.is_empty() {
                break;
            }
            let flags = send_flags() | if urgent { libc::MSG_OOB } else { 0 };
            // SAFETY: send reads at most the length of `bytes`.
            let result = unsafe {
                libc::send(
                    host.stream.as_raw_fd(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                    flags,
                )
            };
            if result > 0 {
                self.endpoint.consume(result as usize);
            } else if result < 0 && !retryable(&io::Error::last_os_error()) {
                self.endpoint.reset_and_close();
                return Err(Closed);
            } else {
                break;
            }
        }
        if self.endpoint.acknowledge_received() {
            if let Some(host) = self.upstream.host() {
                let _ = host.stream.shutdown(Shutdown::Write);
            } else {
                self.endpoint.eof();
            }
        }
        Ok(())
    }

    pub(super) fn read_socket(&mut self, bytes: &mut [u8], now: Instant) -> Result<(), Closed> {
        let Some(host) = self.upstream.host() else {
            return Ok(());
        };
        let fd = host.stream.as_raw_fd();
        let is_dns = self.upstream.dns().is_some();
        let mut budget = if is_dns { DNS_READ_BUDGET } else { MAX_BUFFER };
        // recv stops at the urgent mark, so check for it on POLLPRI and after short reads.
        let mut check_mark = self.oob_pending;
        loop {
            let capacity = self.tx_room().min(bytes.len()).min(budget);
            if capacity == 0 {
                break;
            }
            // SAFETY: the descriptor stays open while the flow holds its stream.
            if check_mark && !is_dns && unsafe { sockatmark(fd) } == 1 {
                self.endpoint.mark_urgent();
                self.oob_pending = false;
            }
            // SAFETY: recv writes at most `capacity`, which fits in `bytes`.
            let count = unsafe { libc::recv(fd, bytes.as_mut_ptr().cast(), capacity, 0) };
            if count > 0 {
                let count = count as usize;
                check_mark = count < capacity;
                budget -= count;
                if let Upstream::Dns { dns, .. } = &mut self.upstream {
                    dns.refresh(now);
                    dns.receive_responses(&bytes[..count], self.endpoint.framed_buffers().1);
                } else {
                    self.endpoint.transmit(&bytes[..count]);
                }
            } else if count == 0 {
                self.endpoint.eof();
                break;
            } else {
                if !retryable(&io::Error::last_os_error()) {
                    self.endpoint.reset_and_close();
                    return Err(Closed);
                }
                break;
            }
        }
        Ok(())
    }
}

/// With `local`, binds to that host port, or a new one if it is 0, so that connections
/// from one guest port share it (RFC 5382 REQ-1), and queues ICMP errors until connected.
fn nonblocking_connect(target: SocketAddr, local: Option<u16>) -> io::Result<TcpStream> {
    let domain = match target {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    // SAFETY: socket takes no pointers.
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a new socket with no other owner.
    let stream = unsafe { TcpStream::from_raw_fd(fd) };
    stream.set_nonblocking(true)?;
    stream.set_nodelay(true)?;
    let socket = stream.as_fd();
    prepare_stream(socket)?;
    if let Some(port) = local {
        set_option(socket, libc::SO_REUSEADDR)?;
        set_option(socket, libc::SO_REUSEPORT)?;
        crate::sys::bind_any(socket, port)?;
        crate::icmp::host_error::watch(socket, true)?;
    }
    let result = match target {
        SocketAddr::V4(target) => {
            let address = crate::sys::sockaddr(*target.ip(), target.port());
            // SAFETY: connect only reads `address`.
            unsafe {
                libc::connect(
                    fd,
                    (&address as *const libc::sockaddr_in).cast(),
                    mem::size_of_val(&address) as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(target) => {
            let address = libc::sockaddr_in6 {
                #[cfg(target_os = "macos")]
                sin6_len: mem::size_of::<libc::sockaddr_in6>() as u8,
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: target.port().to_be(),
                sin6_flowinfo: target.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: target.ip().octets(),
                },
                sin6_scope_id: target.scope_id(),
            };
            // SAFETY: connect only reads `address`.
            unsafe {
                libc::connect(
                    fd,
                    (&address as *const libc::sockaddr_in6).cast(),
                    mem::size_of_val(&address) as libc::socklen_t,
                )
            }
        }
    };

    if result < 0 {
        let error = io::Error::last_os_error();
        if !retryable(&error) && error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
    }
    Ok(stream)
}

/// Keeps urgent data inline, so `sockatmark` locates it, and disables SIGPIPE on macOS.
pub(super) fn prepare_stream(fd: BorrowedFd<'_>) -> io::Result<()> {
    set_option(fd, libc::SO_OOBINLINE)?;
    #[cfg(target_os = "macos")]
    set_option(fd, libc::SO_NOSIGPIPE)?;
    Ok(())
}

fn set_option(fd: BorrowedFd<'_>, option: libc::c_int) -> io::Result<()> {
    crate::sys::set_option(fd, libc::SOL_SOCKET, option, 1)
}

unsafe extern "C" {
    // POSIX; the libc crate does not declare it.
    fn sockatmark(fd: libc::c_int) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn send_flags() -> libc::c_int {
    0
}

#[cfg(not(target_os = "macos"))]
fn send_flags() -> libc::c_int {
    libc::MSG_NOSIGNAL
}
