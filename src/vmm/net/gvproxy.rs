//! A stock gvproxy process per VM, connected to libkrun without a frame relay. libkrun and
//! gvproxy exchange frames as Unix datagrams in gvproxy's vfkit mode, which is faster
//! than its QEMU mode over a Unix stream (see docs/performance.md).
use super::{MTU, NatSubnet};
use crate::config::{PortMapping, Protocol};
use crate::{Result, err, lifecycle, lock, remove_file_if_exists, sys};
use std::env;
use std::ffi::{CStr, OsStr};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const START_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_TIMEOUT: Duration = Duration::from_secs(3);
const LEASE: &str = "nat.lease";
/// The worker's end of the NAT NIC, relative to the VM directory.
const NIC: &str = "nat.sock";

struct StartupDir(PathBuf);

impl StartupDir {
    fn new() -> io::Result<Self> {
        // Keep the Unix socket path short regardless of OMVM_HOME. mkdtemp creates it
        // atomically with mode 0700, so only this user can connect or read its config.
        let mut template = *b"/tmp/omvm-gvproxy.XXXXXXXX\0";
        // SAFETY: mkdtemp edits the writable, NUL-terminated template in place.
        if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        let path = CStr::from_bytes_until_nul(&template).expect("NUL-terminated template");
        Ok(Self(PathBuf::from(OsStr::from_bytes(path.to_bytes()))))
    }
}

impl Drop for StartupDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Reap gvproxy if boot fails. When libkrun exits without unwinding (including
/// SIGKILL), EOF on the socket and stdin instead shuts down gvproxy.
pub struct Gvproxy(Child);

impl Drop for Gvproxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn start(
    vm_dir: &Path,
    ports: &[PortMapping],
    subnet: NatSubnet,
) -> Result<(Gvproxy, OwnedFd)> {
    let lease = lock::open(&vm_dir.join(LEASE))?;
    lifecycle::poll_until(
        EXIT_TIMEOUT,
        "previous gvproxy did not exit",
        || match lease.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e.into()),
        },
    )?;
    // gvproxy sends every frame to the sender address of the first frame it receives.
    // Relative to the VM directory, the working directory of both the worker and gvproxy,
    // that address fits in sun_path however deep the VM directory is.
    env::set_current_dir(vm_dir)?;
    let dir = StartupDir::new()?;
    let socket = dir.0.join("net.sock");
    let mut gvproxy = spawn(&dir.0, &socket, ports, subnet, &lease)?;
    drop(lease);
    remove_file_if_exists(Path::new(NIC))?;
    let nic = UnixDatagram::bind(NIC)?;
    sys::set_datagram_buffers(&nic)?;
    lifecycle::poll_until(START_TIMEOUT, "timeout starting gvproxy", || {
        if let Some(status) = gvproxy.0.try_wait()? {
            return Err(err(format!("gvproxy exited ({status}); see worker log")));
        }
        Ok(nic.connect(&socket).is_ok())
    })?;
    // The connected socket no longer needs gvproxy's name; don't leave it for a second
    // client. Config and token have already been loaded.
    Ok((gvproxy, nic.into()))
}

pub fn wait_for_exit(vm_dir: &Path) -> Result<()> {
    let lease = match File::open(vm_dir.join(LEASE)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    lifecycle::poll_until(EXIT_TIMEOUT, "gvproxy did not release its ports", || {
        Ok(!lock::held(&lease)?)
    })
}

/// Removes the NAT's files from a directory whose VM has exited.
pub fn remove_files(vm_dir: &Path) -> io::Result<()> {
    for file in [NIC, LEASE] {
        remove_file_if_exists(&vm_dir.join(file))?;
    }
    Ok(())
}

fn spawn(
    dir: &Path,
    socket: &Path,
    ports: &[PortMapping],
    subnet: NatSubnet,
    lease: &File,
) -> Result<Gvproxy> {
    let config = dir.join("config.yaml");
    let token = dir.join("token");
    fs::write(&config, configuration(ports, subnet))?;
    write_token(&token)?;

    let mut command = Command::new(program());
    command
        .arg("-config")
        .arg(config)
        .arg("-api-token-file")
        .arg(token)
        .args(["-listen-vfkit", &format!("unixgram://{}", socket.display())])
        // gvproxy treats EOF on this auxiliary connection as fatal even before
        // the guest's first frame. Never send data through this pipe.
        .args(["-listen-stdio", "lifetime"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    // Only the child keeps the NAT lease after exec. It cannot release the
    // lease before its listeners are closed, even if the worker was killed.
    let fd = lease.as_raw_fd();
    // SAFETY: the descriptor stays live through spawn; the hook only calls fcntl.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(Gvproxy(command.spawn().map_err(|e| {
        err(format!(
            "start gvproxy (install with scripts/install-gvproxy.sh or put gvproxy on PATH): {e}"
        ))
    })?))
}

/// SSH ProxyCommand can be invoked by a GUI with no user-local bin directory
/// on PATH. Prefer the pinned copy from omvm's installer, then the one the
/// Homebrew formula installs, when they exist.
fn program() -> PathBuf {
    let installed = env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin/gvproxy"));
    let homebrew =
        cfg!(target_os = "macos").then(|| Path::new(crate::HOMEBREW).join("omvm/libexec/gvproxy"));
    installed
        .into_iter()
        .chain(homebrew)
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("gvproxy"))
}

fn write_token(path: &Path) -> io::Result<()> {
    let mut bytes = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    // gvproxy always serves a control API on the guest gateway. Authenticate it
    // without sharing the token with the guest or inheriting one from the shell.
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = [0; 64];
    for (dst, byte) in token.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        dst[0] = HEX[usize::from(byte >> 4)];
        dst[1] = HEX[usize::from(byte & 15)];
    }
    file.write_all(&token)
}

fn configuration(ports: &[PortMapping], subnet: NatSubnet) -> String {
    let network = subnet.network();
    let prefix = NatSubnet::PREFIX_LEN;
    let gateway = subnet.gateway();
    let guest = subnet.guest();
    // A nonempty identity map and explicit virtual IP list prevent gvproxy from
    // installing its default host-IP-to-loopback translation and ARP alias.
    let mut config = format!(
        "log-level: warning\nstack:\n  mtu: {MTU}\n  subnet: {network}/{prefix}\n  gatewayIP: {gateway}\n  deviceIP: {guest}\n  nat:\n    {gateway}: {gateway}\n  gatewayVirtualIPs: [{gateway}]\n"
    );
    if !ports.is_empty() {
        config.push_str("  forwards:\n");
        for &PortMapping { host, guest: port } in ports {
            let prefix = match host.protocol {
                Protocol::Tcp => "",
                Protocol::Udp => "udp:",
            };
            writeln!(
                config,
                "    {prefix}127.0.0.1:{}: {guest}:{port}",
                host.number
            )
            .unwrap();
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_uses_subnet_and_loopback_forwards() {
        let subnet = "192.168.240.0/24".parse().unwrap();
        let ports: Vec<_> = ["12345:65535", "12345-12346:5353-5354/udp"]
            .into_iter()
            .flat_map(|s| crate::config::port_mappings(s).unwrap())
            .collect();
        let config = configuration(&ports, subnet);
        for entry in [
            "  mtu: 65520",
            "  subnet: 192.168.240.0/24",
            "  gatewayIP: 192.168.240.2",
            "  deviceIP: 192.168.240.15",
            "    192.168.240.2: 192.168.240.2",
            "    127.0.0.1:12345: 192.168.240.15:65535",
            "    udp:127.0.0.1:12345: 192.168.240.15:5353",
            "    udp:127.0.0.1:12346: 192.168.240.15:5354",
        ] {
            assert!(config.lines().any(|line| line == entry), "missing {entry}");
        }
        assert!(!configuration(&[], subnet).contains("forwards:"));
    }

    #[test]
    #[ignore = "requires the pinned gvproxy binary on PATH"]
    fn gvproxy_exits_if_worker_dies_before_connecting() {
        let dir = StartupDir::new().unwrap();
        let socket = dir.0.join("net.sock");
        let lease = lock::open(&dir.0.join(LEASE)).unwrap();
        lease.lock().unwrap();
        let mut gvproxy = spawn(&dir.0, &socket, &[], NatSubnet::DEFAULT, &lease).unwrap();
        drop(lease);
        lifecycle::poll_until(START_TIMEOUT, "gvproxy didn't start listening", || {
            assert!(gvproxy.0.try_wait()?.is_none(), "gvproxy exited early");
            Ok(socket.try_exists()?)
        })
        .unwrap();
        let probe = File::open(dir.0.join(LEASE)).unwrap();
        assert!(lock::held(&probe).unwrap(), "gvproxy dropped the NAT lease");
        // The worker normally keeps the pipe unwritten and open. SIGKILL drops
        // it, even if the worker hasn't connected the data socket yet.
        drop(gvproxy.0.stdin.take().unwrap());
        lifecycle::poll_until(START_TIMEOUT, "gvproxy didn't exit", || {
            Ok(gvproxy.0.try_wait()?.is_some())
        })
        .unwrap();
        assert!(!lock::held(&probe).unwrap(), "NAT lease survived gvproxy");
    }
}
