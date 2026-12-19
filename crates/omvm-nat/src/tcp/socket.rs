//! Nonblocking host socket setup and I/O, including platform-specific SIGPIPE handling.

use super::{MAX_BUFFER, Reply, Tcp};
use crate::sys::retryable;
use std::{
    io, mem,
    net::{SocketAddr, TcpStream},
    os::fd::{FromRawFd, RawFd},
    time::Instant,
};

const DNS_READ_BUDGET: usize = 64 * 1024;

/// A connect timer belongs to the host socket, not the guest TCP handshake.
pub(super) struct HostSocket {
    pub(super) stream: TcpStream,
    pub(super) deadline: Option<Instant>,
}

impl HostSocket {
    pub(super) fn connected(stream: TcpStream) -> Self {
        Self {
            stream,
            deadline: None,
        }
    }

    pub(super) fn connect(
        target: SocketAddr,
        local: Option<u16>,
        deadline: Instant,
    ) -> io::Result<Self> {
        Ok(Self {
            stream: nonblocking_connect(target, local)?,
            deadline: Some(deadline),
        })
    }

    pub(super) fn poll_connect(&mut self, events: libc::c_short, now: Instant) -> Result<(), i32> {
        let Some(deadline) = self.deadline else {
            return Ok(());
        };
        if now >= deadline {
            return Err(libc::ETIMEDOUT);
        }
        if events & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) != 0 {
            if let Ok(Some(error)) = self.stream.take_error() {
                return Err(error.raw_os_error().unwrap_or(libc::EIO));
            }
            self.deadline = None;
        }
        Ok(())
    }
}

impl Tcp {
    pub(super) fn flush_socket(&mut self, mut ack_needed: bool, send: &mut impl FnMut(Reply<'_>)) {
        let mut wrote = false;
        while !self.rx.is_empty() && self.connect_deadline().is_none() {
            let (first, second) = self.rx.as_slices();
            let mut bytes = if first.is_empty() { second } else { first };
            let mut flags = send_flags();
            // Send the guest's urgent octet alone with MSG_OOB, which marks it as urgent.
            if let Some(urgent) = self.rx_urgent {
                let front = self.rcv_nxt.wrapping_sub(self.rx.len() as u32);
                match urgent.wrapping_sub(front) as usize {
                    0 => {
                        bytes = &bytes[..1];
                        flags |= libc::MSG_OOB;
                    }
                    offset if offset < bytes.len() => bytes = &bytes[..offset],
                    _ => {}
                }
            }
            let result =
                unsafe { libc::send(self.fd(), bytes.as_ptr().cast(), bytes.len(), flags) };
            if result > 0 {
                if flags & libc::MSG_OOB != 0 {
                    self.rx_urgent = None;
                }
                self.rx.drain(..result as usize);
                wrote = true;
            } else if result < 0 && !retryable(&io::Error::last_os_error()) {
                self.reset_and_close(send);
                return;
            } else {
                break;
            }
        }
        // A window update, sent only when receiver SWS avoidance opens the window.
        ack_needed |= wrote && self.window_to_offer() > self.receive_window();
        if self.peer_fin && self.rx.is_empty() && !self.rx_fin {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            if self.host.is_some() {
                unsafe { libc::shutdown(self.fd(), libc::SHUT_WR) };
            } else {
                self.socket_eof = true;
            }
            self.rx_fin = true;
            ack_needed = true;
        }
        if ack_needed {
            self.emit_ack(send);
        }
    }

    pub(super) fn read_socket(
        &mut self,
        bytes: &mut [u8],
        now: Instant,
        send: &mut impl FnMut(Reply<'_>),
    ) {
        let mut budget = if self.dns.is_some() {
            DNS_READ_BUDGET
        } else {
            MAX_BUFFER
        };
        // recv stops at the urgent mark, so check for it on POLLPRI and after short reads.
        let mut check_mark = self.oob_pending;
        while !self.socket_eof {
            let capacity = self.tx_room().min(bytes.len()).min(budget);
            if capacity == 0 {
                break;
            }
            // SAFETY: the descriptor stays open while the flow holds its stream.
            if check_mark && self.dns.is_none() && unsafe { sockatmark(self.fd()) } == 1 {
                self.tx_urgent = Some(self.snd_nxt.wrapping_add(self.tx.len() as u32));
                self.oob_pending = false;
            }
            let count = unsafe { libc::recv(self.fd(), bytes.as_mut_ptr().cast(), capacity, 0) };
            if count > 0 {
                let count = count as usize;
                check_mark = count < capacity;
                budget -= count;
                if let Some(dns) = &mut self.dns {
                    dns.refresh(now);
                    dns.receive_responses(&bytes[..count], &mut self.tx);
                } else {
                    self.tx.extend(&bytes[..count]);
                }
            } else if count == 0 {
                self.socket_eof = true;
                break;
            } else {
                if !retryable(&io::Error::last_os_error()) {
                    self.reset_and_close(send);
                }
                break;
            }
        }
    }
}

/// With `local`, binds to that host port, or a new one if it is 0, so that connections
/// from one guest port share it (RFC 5382 REQ-1), and queues ICMP errors until connected.
fn nonblocking_connect(target: SocketAddr, local: Option<u16>) -> io::Result<TcpStream> {
    let domain = match target {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { TcpStream::from_raw_fd(fd) };
    stream.set_nonblocking(true)?;
    stream.set_nodelay(true)?;
    prepare_stream(fd)?;
    if let Some(port) = local {
        set_option(fd, libc::SO_REUSEADDR)?;
        set_option(fd, libc::SO_REUSEPORT)?;
        crate::sys::bind_any(fd, port)?;
        crate::icmp::host_error::watch(fd, true)?;
    }
    let result = match target {
        SocketAddr::V4(target) => {
            let address = crate::sys::sockaddr(*target.ip(), target.port());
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
pub(super) fn prepare_stream(fd: RawFd) -> io::Result<()> {
    set_option(fd, libc::SO_OOBINLINE)?;
    #[cfg(target_os = "macos")]
    set_option(fd, libc::SO_NOSIGPIPE)?;
    Ok(())
}

fn set_option(fd: RawFd, option: libc::c_int) -> io::Result<()> {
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
