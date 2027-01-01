//! Raw IPv4 socket calls that the standard library does not offer.

use std::{
    io,
    net::{Ipv4Addr, UdpSocket},
    os::fd::{AsFd, AsRawFd, BorrowedFd},
};

pub(crate) fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

/// This host's interface addresses, freed on drop.
struct Interfaces(*mut libc::ifaddrs);

impl Interfaces {
    fn list() -> io::Result<Self> {
        let mut list = std::ptr::null_mut();
        // SAFETY: getifaddrs stores a list that stays valid until freeifaddrs.
        if unsafe { libc::getifaddrs(&mut list) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(list))
    }

    fn iter(&self) -> impl Iterator<Item = &libc::ifaddrs> {
        // SAFETY: the list lives as long as `self`, and its links are null or valid.
        let first = unsafe { self.0.as_ref() };
        // SAFETY: as above.
        std::iter::successors(first, |entry| unsafe { entry.ifa_next.as_ref() })
    }
}

impl Drop for Interfaces {
    fn drop(&mut self) {
        // SAFETY: the list came from getifaddrs and is freed once.
        unsafe { libc::freeifaddrs(self.0) };
    }
}

/// The address family of an entry of `Interfaces`.
fn family(entry: &libc::ifaddrs) -> Option<libc::c_int> {
    // SAFETY: an entry's address is null or valid.
    let address = unsafe { entry.ifa_addr.as_ref() }?;
    Some(address.sa_family.into())
}

/// The IPv4 address of an entry of `Interfaces`.
fn ipv4(entry: &libc::ifaddrs) -> Option<Ipv4Addr> {
    if family(entry)? != libc::AF_INET {
        return None;
    }
    // SAFETY: an AF_INET address is a sockaddr_in.
    let address = unsafe { *entry.ifa_addr.cast::<libc::sockaddr_in>() };
    Some(Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()))
}

/// Whether `ip` is an address of one of this host's interfaces. An error counts as yes.
pub(crate) fn is_host_address(ip: Ipv4Addr) -> bool {
    Interfaces::list().map_or(true, |list| {
        list.iter().any(|entry| ipv4(entry) == Some(ip))
    })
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
    fd: BorrowedFd<'_>,
    level: libc::c_int,
    option: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: the option value is a c_int that outlives the call.
    let result = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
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

pub(crate) fn prepare_udp(socket: &UdpSocket) -> io::Result<()> {
    socket.set_nonblocking(true)?;
    // macOS defaults to a 9 KiB UDP send buffer, which drops datagrams of a burst. On
    // failure the default buffer remains.
    if cfg!(target_os = "macos") {
        let _ = set_option(socket.as_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, 1 << 20);
    }
    Ok(())
}

/// Binds to `port` on every local address; 0 picks a free port.
pub(crate) fn bind_any(fd: BorrowedFd<'_>, port: u16) -> io::Result<()> {
    let address = sockaddr(Ipv4Addr::UNSPECIFIED, port);
    // SAFETY: the address outlives the call.
    let result = unsafe {
        libc::bind(
            fd.as_raw_fd(),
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
    fd: BorrowedFd<'_>,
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
    let interfaces = Interfaces::list().ok()?;
    // SAFETY: an entry's name is a NUL-terminated string.
    let name = |entry: &libc::ifaddrs| unsafe { CStr::from_ptr(entry.ifa_name) }.to_owned();
    let routed = interfaces
        .iter()
        .filter(|entry| ipv4(entry) == Some(*local.ip()))
        .last()
        .map(name)?;
    let link = interfaces.iter().find(|entry| {
        family(entry) == Some(libc::AF_LINK) && !entry.ifa_data.is_null() && name(entry) == routed
    })?;
    // SAFETY: the data of an AF_LINK entry is an if_data.
    let mtu = unsafe { (*link.ifa_data.cast::<libc::if_data>()).ifi_mtu };
    u16::try_from(mtu).ok()
}
