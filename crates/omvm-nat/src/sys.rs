//! Raw IPv4 socket calls that the standard library does not offer.

use std::{
    io,
    net::{Ipv4Addr, UdpSocket},
    os::fd::{AsRawFd, RawFd},
};

pub(crate) fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// Whether `ip` is an address of one of this host's interfaces. An error counts as yes.
pub(crate) fn is_host_address(ip: Ipv4Addr) -> bool {
    let mut list = std::ptr::null_mut();
    // SAFETY: getifaddrs returns a list that stays valid until freeifaddrs.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return true;
    }
    let mut found = false;
    let mut cursor = list;
    while let Some(entry) = unsafe { cursor.as_ref() } {
        if let Some(address) = unsafe { entry.ifa_addr.as_ref() }
            && i32::from(address.sa_family) == libc::AF_INET
        {
            let address = unsafe { *entry.ifa_addr.cast::<libc::sockaddr_in>() };
            found |= address.sin_addr.s_addr == u32::from_ne_bytes(ip.octets());
        }
        cursor = entry.ifa_next;
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

pub(crate) fn sockaddr(ip: Ipv4Addr, port: u16) -> libc::sockaddr_in {
    libc::sockaddr_in {
        #[cfg(target_os = "macos")]
        sin_len: size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(ip.octets()),
        },
        sin_zero: [0; 8],
    }
}

pub(crate) fn set_option(
    fd: RawFd,
    level: libc::c_int,
    option: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: the option value is a c_int that outlives the call.
    let result = unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&value as *const libc::c_int).cast(),
            size_of_val(&value) as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl only reads and sets the descriptor's status flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn prepare_udp(socket: &UdpSocket) -> io::Result<()> {
    socket.set_nonblocking(true)?;
    // macOS defaults to a 9 KiB UDP send buffer, which drops datagrams of a burst. On
    // failure the default buffer remains.
    if cfg!(target_os = "macos") {
        let _ = set_option(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            1 << 20,
        );
    }
    Ok(())
}

/// Binds to `port` on every local address; 0 picks a free port.
pub(crate) fn bind_any(fd: RawFd, port: u16) -> io::Result<()> {
    let address = sockaddr(Ipv4Addr::UNSPECIFIED, port);
    // SAFETY: the address outlives the call.
    let result = unsafe {
        libc::bind(
            fd,
            (&address as *const libc::sockaddr_in).cast(),
            size_of_val(&address) as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Sends with this TTL and DF bit. `current` caches the last setting.
pub(crate) fn set_path(
    fd: RawFd,
    current: &mut Option<(u8, bool)>,
    ttl: u8,
    df: bool,
) -> io::Result<()> {
    if *current != Some((ttl, df)) {
        set_option(fd, libc::IPPROTO_IP, libc::IP_TTL, ttl.into())?;
        #[cfg(target_os = "linux")]
        set_option(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            if df {
                libc::IP_PMTUDISC_DO
            } else {
                libc::IP_PMTUDISC_DONT
            },
        )?;
        #[cfg(target_os = "macos")]
        set_option(fd, libc::IPPROTO_IP, libc::IP_DONTFRAG, df.into())?;
        *current = Some((ttl, df));
    }
    Ok(())
}

/// The MTU of the interface that routes to `dst`.
#[cfg(target_os = "macos")]
pub(crate) fn interface_mtu(dst: Ipv4Addr) -> Option<u16> {
    use std::{
        ffi::CStr,
        net::{SocketAddr, UdpSocket},
    };
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe.connect((dst, 9)).ok()?;
    let SocketAddr::V4(local) = probe.local_addr().ok()? else {
        return None;
    };
    let mut list = std::ptr::null_mut();
    // SAFETY: getifaddrs returns a list that stays valid until freeifaddrs.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let (mut name, mut links) = (None, Vec::new());
    let mut cursor = list;
    while let Some(entry) = unsafe { cursor.as_ref() } {
        if let Some(address) = unsafe { entry.ifa_addr.as_ref() } {
            let entry_name = unsafe { CStr::from_ptr(entry.ifa_name) };
            match i32::from(address.sa_family) {
                libc::AF_INET
                    if unsafe {
                        (*entry.ifa_addr.cast::<libc::sockaddr_in>())
                            .sin_addr
                            .s_addr
                    } == u32::from_ne_bytes(local.ip().octets()) =>
                {
                    name = Some(entry_name.to_owned());
                }
                libc::AF_LINK if !entry.ifa_data.is_null() => {
                    let mtu = unsafe { (*entry.ifa_data.cast::<libc::if_data>()).ifi_mtu };
                    links.push((entry_name.to_owned(), mtu));
                }
                _ => {}
            }
        }
        cursor = entry.ifa_next;
    }
    unsafe { libc::freeifaddrs(list) };
    let name = name?;
    let (_, mtu) = links.into_iter().find(|(link, _)| *link == name)?;
    u16::try_from(mtu).ok()
}
