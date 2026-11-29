//! Linux guest networking: a passt child process provides user-mode NAT.
use super::{DNS, GATEWAY, GUEST, MTU, PREFIX_LEN};
use crate::{Result, err, remove_file_if_exists};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Kills passt if the worker fails before booting. After a successful boot
/// libkrun exits without unwinding; passt then stops on socket EOF instead.
pub struct Passt(Child);

impl Drop for Passt {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts passt with `ports` forwarded from host 127.0.0.1 to the guest.
/// Returns the guard and the socket to hand to libkrun's virtio-net.
pub fn start(dir: &Path, ports: &[(u16, u16)]) -> Result<(Passt, UnixStream)> {
    let (ours, peer) = UnixStream::pair()?;
    // passt writes its pid file once it is ready to serve.
    let ready = dir.join("passt.ready");
    remove_file_if_exists(&ready)?;
    let mut cmd = Command::new("passt");
    cmd.args(["-f", "-e", "-4", "-u", "none", "--fd", "0", "--pid"])
        .arg(&ready)
        .args(["-m", &MTU.to_string()])
        // The guest configures these itself. The gateway address must not reach
        // host loopback services.
        .args(["--no-dhcp", "--no-map-gw", "-a", &GUEST.to_string()])
        .args(["-n", &PREFIX_LEN.to_string(), "-g", &GATEWAY.to_string()])
        .args(["--dns-forward", &DNS.to_string()])
        // --fd serves only this socket. The worker holds the only peer, so even
        // SIGKILL of the worker stops passt.
        .stdin(Stdio::from(OwnedFd::from(peer)));
    for (host, guest) in ports {
        cmd.arg("-t").arg(format!("127.0.0.1/{host}:{guest}"));
    }
    let mut passt = Passt(cmd.spawn().map_err(|e| err(format!("start passt: {e}")))?);
    let deadline = Instant::now() + START_TIMEOUT;
    while !ready.try_exists()? {
        if let Some(status) = passt.0.try_wait()? {
            return Err(err(format!("passt exited ({status}); see worker log")));
        }
        if Instant::now() >= deadline {
            return Err(err("timeout starting passt"));
        }
        thread::sleep(POLL_INTERVAL);
    }
    fs::remove_file(ready)?;
    Ok((passt, ours))
}
