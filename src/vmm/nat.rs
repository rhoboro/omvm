//! Launches the per-VM user-mode NAT in a child of the worker.
use super::MTU;
use crate::config::{self, Config, port_mappings};
use crate::network::Subnet;
use crate::{Result, err, file, lock, sys};
use omvm_libkrun::Context;
use omvm_nat::{Nat, Network};
use std::env;
use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::{self, PipeReader, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

const NAT_SUBNET_ENV: &str = "OMVM_NAT_SUBNET";

/// The NAT's /24 network, from `OMVM_NAT_SUBNET`.
#[derive(Clone, Copy)]
pub struct NatSubnet(Subnet);

impl NatSubnet {
    pub const DEFAULT: Self = Self(Subnet::new(Ipv4Addr::new(10, 0, 2, 0), 24));

    pub fn from_env() -> Result<Self> {
        match env::var(NAT_SUBNET_ENV) {
            Ok(value) => value.parse(),
            Err(env::VarError::NotPresent) => Ok(Self::DEFAULT),
            Err(env::VarError::NotUnicode(_)) => Err(err("OMVM_NAT_SUBNET must be UTF-8")),
        }
    }

    pub const fn subnet(self) -> Subnet {
        self.0
    }

    fn host(self, last: u8) -> Ipv4Addr {
        let [a, b, c, _] = self.0.network.octets();
        Ipv4Addr::new(a, b, c, last)
    }

    pub fn guest(self) -> Ipv4Addr {
        self.host(15)
    }

    pub fn gateway(self) -> Ipv4Addr {
        self.host(2)
    }
}

impl FromStr for NatSubnet {
    type Err = Box<dyn std::error::Error + Send + Sync>;

    fn from_str(value: &str) -> Result<Self> {
        match value.parse::<Subnet>() {
            Ok(subnet) if subnet.prefix == Self::DEFAULT.0.prefix => Ok(Self(subnet)),
            _ => Err(err(
                "OMVM_NAT_SUBNET must be an IPv4 /24 network address (e.g. 192.168.240.0/24)",
            )),
        }
    }
}

const START_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_TIMEOUT: Duration = Duration::from_secs(3);
const LEASE: &str = "nat.lease";
const HELD: &str = "NAT did not release its ports";
const MAC: [u8; 6] = [0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xee];

/// Reap NAT if boot fails. A worker that exits without unwinding closes the lifetime pipe.
pub struct Process {
    child: Child,
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Pending {
    process: Process,
    ready: PipeReader,
    nic: UnixDatagram,
}

impl Pending {
    /// Attach the NIC once NAT has bound all requested host ports. Keep the guard until VM entry.
    pub fn connect(self, ctx: &mut Context) -> Result<Process> {
        let Pending {
            process,
            mut ready,
            nic,
        } = self;
        let mut fds = [sys::pollfd(ready.as_raw_fd(), libc::POLLIN)];
        let deadline = Instant::now() + START_TIMEOUT;
        while !sys::poll(
            &mut fds,
            Some(deadline.saturating_duration_since(Instant::now())),
        )? {
            if Instant::now() >= deadline {
                return Err(err("timeout starting NAT"));
            }
        }
        if ready.read(&mut [0])? != 1 {
            return Err(err("NAT exited during startup; see worker log"));
        }
        ctx.add_net(nic.into(), MAC)?;
        Ok(process)
    }
}

pub fn launch(vm_dir: &Path, config: &Config, subnet: NatSubnet) -> Result<Pending> {
    wait_for_exit(vm_dir)?;
    let lease = lock::open(&vm_dir.join(LEASE))?;
    match lease.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(err(HELD)),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    let (nic, frames) = sys::datagram_pair()?;
    let (ready, signal) = io::pipe()?;
    let mut command = Command::new(env::current_exe()?);
    command
        .arg("__nat")
        .arg(frames.as_raw_fd().to_string())
        .arg(lease.as_raw_fd().to_string())
        .arg(subnet.guest().to_string())
        .arg(subnet.gateway().to_string())
        .args(config.ports.iter().map(ToString::to_string))
        .args(config.host_ports.iter().map(ToString::to_string))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(signal));
    sys::inherit_fd(&mut command, frames.into());
    sys::inherit_fd(&mut command, lease.into());
    let process = Process {
        child: command.spawn()?,
    };
    Ok(Pending {
        process,
        ready,
        nic,
    })
}

pub fn worker(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    fn parse<T: FromStr>(arg: Option<OsString>) -> Result<T> {
        arg.and_then(|arg| arg.to_str()?.parse().ok())
            .ok_or_else(|| err("invalid NAT worker argument"))
    }
    let frames: RawFd = parse(args.next())?;
    let lease: RawFd = parse(args.next())?;
    if frames < 3 || lease < 3 || frames == lease {
        return Err(err("invalid NAT descriptors"));
    }
    let guest = parse(args.next())?;
    let gateway = parse(args.next())?;
    let mut mappings = Vec::new();
    let mut host_ports = Vec::new();
    for arg in args {
        let value = arg
            .to_str()
            .ok_or_else(|| err("invalid NAT port mapping"))?;
        if value.contains(':') {
            mappings.extend(port_mappings(value)?);
        } else {
            host_ports.extend(config::host_ports(value)?);
        }
    }
    // SAFETY: launch transferred ownership of this open descriptor through exec.
    let _lease = unsafe { File::from_raw_fd(lease) };
    // SAFETY: as above.
    let frames = unsafe { UnixDatagram::from_raw_fd(frames) };
    let nat = Nat::new(
        frames,
        Network {
            guest,
            gateway,
            mac: MAC,
            mtu: MTU,
        },
        &mappings,
        &host_ports,
    )?;
    io::stdout().write_all(&[1])?;
    io::stdout().flush()?;
    // `run` consumes NAT, closing its listeners before `_lease` unlocks, including on EOF.
    nat.run(io::stdin().as_fd())?;
    Ok(())
}

pub fn wait_for_exit(vm_dir: &Path) -> Result<()> {
    lock::wait_released(&vm_dir.join(LEASE), EXIT_TIMEOUT, HELD, || ())
}

/// Removes the NAT's lease and any socket left by older versions after a VM exits.
pub fn remove_files(vm_dir: &Path) -> io::Result<()> {
    for file in ["nat.sock", LEASE] {
        file::remove_if_exists(&vm_dir.join(file))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nat_subnet_keeps_static_host_offsets() {
        for (subnet, guest, gateway) in [
            (NatSubnet::DEFAULT, "10.0.2.15", "10.0.2.2"),
            (
                "192.168.240.0/24".parse().unwrap(),
                "192.168.240.15",
                "192.168.240.2",
            ),
        ] {
            assert_eq!(subnet.guest().to_string(), guest);
            assert_eq!(subnet.gateway().to_string(), gateway);
        }
    }

    #[test]
    fn nat_subnet_requires_an_ipv4_24_network_address() {
        for value in [
            "",
            "192.168.240.0",
            "192.168.240.0/25",
            "192.168.240.15/24",
            "::/24",
        ] {
            assert!(value.parse::<NatSubnet>().is_err(), "{value}");
        }
    }
}
