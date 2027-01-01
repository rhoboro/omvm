//! ICMP errors that the host received for the NAT's datagrams, from each socket's error
//! queue on Linux. Unprivileged macOS sockets cannot read them.

use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::BorrowedFd,
};

use crate::wire::IcmpError;

pub(crate) struct HostError {
    /// The router or host that reported the error, or `None` for the host's own stack.
    pub from: Option<Ipv4Addr>,
    pub icmp: IcmpError,
    pub remote: SocketAddrV4,
    /// The first 8 transport bytes of the host's datagram, with the UDP source port as 0.
    pub header: [u8; 8],
}

#[cfg(target_os = "linux")]
use {crate::UDP, std::os::fd::AsRawFd};

/// Starts or stops queueing the errors of `fd` for `drain`.
#[cfg(target_os = "linux")]
pub(crate) fn watch(fd: BorrowedFd<'_>, on: bool) -> io::Result<()> {
    crate::sys::set_option(fd, libc::IPPROTO_IP, libc::IP_RECVERR, on.into())
}

#[cfg(target_os = "macos")]
pub(crate) fn watch(_fd: BorrowedFd<'_>, _on: bool) -> io::Result<()> {
    Ok(())
}

/// Reads the queued errors of a socket that sends `protocol`.
#[cfg(target_os = "linux")]
pub(crate) fn drain(fd: BorrowedFd<'_>, protocol: u8, mut f: impl FnMut(HostError)) {
    let mut data = [0u8; 65536];
    let mut control = [0u64; 64];
    loop {
        // SAFETY: sockaddr_in is plain data, valid as zeros.
        let mut name: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        // SAFETY: msghdr is plain data, valid as zeros.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_name = (&mut name as *mut libc::sockaddr_in).cast();
        message.msg_namelen = size_of_val(&name) as libc::socklen_t;
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of_val(&control);
        // SAFETY: `message` points at live buffers and gives their lengths.
        let n = unsafe {
            libc::recvmsg(
                fd.as_raw_fd(),
                &mut message,
                libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            return;
        }
        let remote = SocketAddrV4::new(
            Ipv4Addr::from(name.sin_addr.s_addr.to_ne_bytes()),
            u16::from_be(name.sin_port),
        );
        // SAFETY: the kernel filled `control` with well-formed control messages.
        let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&message) };
        while !cmsg.is_null() {
            // SAFETY: a non-null `cmsg` points at a whole control message.
            let (level, kind) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type) };
            if level == libc::IPPROTO_IP && kind == libc::IP_RECVERR {
                // SAFETY: IP_RECVERR carries a sock_extended_err and the offender's address.
                let (ee, offender) = unsafe {
                    let err = libc::CMSG_DATA(cmsg).cast::<libc::sock_extended_err>();
                    let offender = libc::SO_EE_OFFENDER(err).cast::<libc::sockaddr_in>();
                    (err.read_unaligned(), offender.read_unaligned())
                };
                let header = if protocol == UDP {
                    let mut header = [0; 8];
                    header[2..4].copy_from_slice(&remote.port().to_be_bytes());
                    header[4..6]
                        .copy_from_slice(&((8 + n as usize).min(65535) as u16).to_be_bytes());
                    Some(header)
                } else {
                    data.get(..8)
                        .filter(|_| n >= 8)
                        .map(|h| h.try_into().unwrap())
                };
                let mtu = ee.ee_info as u16;
                let error = match ee.ee_origin {
                    libc::SO_EE_ORIGIN_ICMP => Some((
                        Some(Ipv4Addr::from(offender.sin_addr.s_addr.to_ne_bytes())),
                        match [ee.ee_type, ee.ee_code] {
                            [3, 4] => IcmpError::fragmentation_needed(mtu),
                            // The pointer to the header's problem.
                            kind @ [12, _] => IcmpError {
                                kind,
                                rest: [ee.ee_info as u8, 0, 0, 0],
                            },
                            kind => IcmpError { kind, rest: [0; 4] },
                        },
                    )),
                    // A datagram with DF set that exceeds the path MTU.
                    libc::SO_EE_ORIGIN_LOCAL if ee.ee_errno == libc::EMSGSIZE as u32 => {
                        Some((None, IcmpError::fragmentation_needed(mtu)))
                    }
                    _ => None,
                };
                if let (Some((from, icmp)), Some(header)) = (error, header) {
                    f(HostError {
                        from,
                        icmp,
                        remote,
                        header,
                    });
                }
            }
            // SAFETY: `cmsg` belongs to `message`.
            cmsg = unsafe { libc::CMSG_NXTHDR(&message, cmsg) };
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn drain(_fd: BorrowedFd<'_>, _protocol: u8, _f: impl FnMut(HostError)) {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn linux_queues_a_port_unreachable_for_an_unconnected_socket() {
        use std::{net::UdpSocket, os::fd::AsFd};
        let closed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target = closed.local_addr().unwrap();
        drop(closed);
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        watch(socket.as_fd(), true).unwrap();
        socket.send_to(b"hello", target).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut errors = Vec::new();
        drain(socket.as_fd(), UDP, |error| errors.push(error));
        let [error] = errors.as_slice() else {
            panic!("expected one error");
        };
        assert_eq!(
            (error.from, error.icmp.kind),
            (Some(Ipv4Addr::LOCALHOST), [3, 3])
        );
        assert_eq!(error.remote.port(), target.port());
        assert_eq!(
            error.header[..6],
            [
                &[0, 0][..],
                &target.port().to_be_bytes(),
                &13u16.to_be_bytes()
            ]
            .concat()
        );
    }
}
