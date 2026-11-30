//! The VM worker: the process that runs one VM through libkrun.
//!
//! `runtime::start` spawns `omvm __worker DIR FD CONFIG` detached from the terminal.
//! The worker holds the VM's `lease` lock (FD) for its whole life, so the lock
//! being taken means the VM is running. It then:
//!
//! 1. configures a libkrun context: CPUs and memory, optionally nested
//!    virtualization, the boot root and config directory over virtio-fs,
//!    the disks over virtio-blk, `/omvm-init` as the guest's init, the guest's
//!    sshd, stop requests and disk freezes over vsock as the `ssh.sock`,
//!    `ctl.sock` and `freeze.sock` Unix sockets, and optionally the host SSH
//!    agent and host [`action`]s over vsock;
//! 2. starts host networking ([`passt`] on Linux, [`slirp`] on macOS) with the
//!    configured TCP port forwards;
//! 3. enters the VM. libkrun exits the process when the guest powers off.
//!
//! `runtime::stop` asks the guest to power off over `ctl.sock` and, as a last resort,
//! kills the worker by the PID it records in the lease.
mod action;
mod dl;
mod libkrun;
#[cfg(target_os = "linux")]
mod passt;
#[cfg(target_os = "macos")]
mod slirp;

use crate::{
    Result, base,
    disk::Disk,
    err, ssh,
    vm::{self, Vm},
};
use libkrun::Context;
use std::ffi::CStr;
use std::fs::{self, File};
use std::net::Ipv4Addr;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

/// Guest vsock port forwarded to the host's `SSH_AUTH_SOCK`.
const AGENT_PORT: u32 = 6001;
/// Guest vsock port bridged to sshd by /omvm-init.
const SSH_PORT: u32 = 22;
/// Guest vsock port on which /omvm-init takes a connection as a request to stop.
const CONTROL_PORT: u32 = 6002;
/// Guest vsock port on which /omvm-init freezes the overlay disk for the connection.
const FREEZE_PORT: u32 = 6003;
/// Guest vsock port forwarded to the worker's host action server.
const ACTION_PORT: u32 = 6004;
/// The guest's static IPv4 network, the same with passt and libslirp
/// (QEMU user-mode defaults).
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const PREFIX_LEN: u8 = 24;
const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
/// The largest MTU passt and libslirp support. At 1500, their per-frame work limits TCP throughput.
const MTU: u16 = 65520;
/// The crypto self-tests delay every boot by about 40 ms, as in Kata Containers' guests.
const KERNEL_PARAMS: &[&CStr] = &[c"cryptomgr.notests=1"];
const GUEST_INIT: &str = include_str!("../../guest/omvm-init");
const GUEST_BUILD: &str = include_str!("../../guest/omvm-build");

/// Entry point of `omvm __worker`. Returns only if the VM failed to start.
pub fn worker(dir: PathBuf, lease: RawFd, config_dir: &Path) -> Result<()> {
    // The lease must not leak into passt or other helpers.
    if lease < 3 || unsafe { libc::fcntl(lease, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(err("missing worker lease"));
    }
    // SAFETY: the launcher transferred ownership of this open descriptor to this process.
    let lease = unsafe { File::from_raw_fd(lease) };
    // For a forced stop (see runtime::stop) and release checks (see Vm::worker_is_current).
    lease.set_len(0)?;
    lease.write_all_at(vm::lease_text(std::process::id()).as_bytes(), 0)?;
    run(&Vm { dir }, config_dir)
}

fn run(vm: &Vm, config_dir: &Path) -> Result<()> {
    let config = vm.config()?;
    let ctx = Context::new()?;
    ctx.set_resources(config.cpu, config.mem)?;
    ctx.reclaim_free_memory()?;
    if config.nested {
        ctx.enable_nested_virt()?;
    }

    let mut variables =
        format!("SSH_PORT={SSH_PORT}\nCONTROL_PORT={CONTROL_PORT}\nFREEZE_PORT={FREEZE_PORT}\n");
    let rescue = vm.rescue().exists();
    if rescue {
        variables.push_str("RESCUE=1\n");
    }
    // Rescue boots without the host agent.
    let agent = config.ssh_agent && !rescue;
    if agent {
        variables.push_str(&format!("AGENT_PORT={AGENT_PORT}\n"));
    }
    // The keys come with the script, so the guest needs no config mount.
    let guest_config = vm.guest_config();
    for (name, file) in [
        ("AUTHORIZED_KEY", "key.pub"),
        ("HOST_KEY", "ssh_host_ed25519_key"),
    ] {
        let text = fs::read_to_string(guest_config.join(file))?;
        variables.push_str(&format!("{name}={}\n", ssh::quote(text.trim_end())));
    }
    if config.actions {
        variables.push_str(&action::start(vm, ACTION_PORT, config_dir)?);
    }
    set_root(&ctx, &vm.dir, GUEST_INIT, &variables)?;

    // Storage: the guest mounts these by tag and label in /omvm-init.
    for disk in Disk::ALL {
        ctx.add_disk(disk.name(), &disk.path(&vm.dir), false)?;
    }
    ctx.add_disk("base", &base::disk(&vm.dir), true)?;
    ctx.map_vsock_port(SSH_PORT, &vm.ssh_socket(), true)?;
    ctx.map_vsock_port(CONTROL_PORT, &vm.control_socket(), true)?;
    ctx.map_vsock_port(FREEZE_PORT, &vm.freeze_socket(), true)?;

    if agent {
        let socket = std::env::var_os("SSH_AUTH_SOCK").ok_or_else(|| {
            err("SSH_AUTH_SOCK is not set; start an SSH agent (this VM uses --ssh-agent)")
        })?;
        ctx.map_vsock_port(AGENT_PORT, Path::new(&socket), false)?;
    }
    if config.actions {
        ctx.map_vsock_port(ACTION_PORT, &vm.action_socket(), false)?;
    }

    start(ctx, &vm.dir, &config.ports)
}

/// Starts host networking and enters the VM. `dir` holds passt's ready file.
#[cfg_attr(target_os = "macos", allow(unused_variables))]
fn start(ctx: Context, dir: &Path, ports: &[(u16, u16)]) -> Result<()> {
    // Keep `_passt` alive until the VM is entered.
    #[cfg(target_os = "linux")]
    let (_passt, nic) = passt::start(dir, ports)?;
    #[cfg(target_os = "macos")]
    let nic = slirp::start(ports)?;
    ctx.add_net(nic.into())?;
    ctx.start()
}

/// Entry point of `omvm __build`: runs guest/omvm-build to fill the base disk in `dir`.
pub fn builder(dir: &Path) -> Result<()> {
    let ctx = Context::new()?;
    ctx.set_resources(2, 1024)?;
    set_root(&ctx, dir, GUEST_BUILD, &format!("DONE={}\n", base::DONE))?;
    ctx.add_disk("base", &base::disk(dir), false)?;
    start(ctx, dir, &[])
}

/// `script` with `variables`, lines of `NAME=VALUE`, right after its shebang.
fn after_shebang(script: &str, variables: &str) -> String {
    let (shebang, body) = script.split_once('\n').expect("boot script has a shebang");
    format!("{shebang}\n{variables}{body}")
}

/// `script` with the values it shares with the host set right after its shebang.
fn with_variables(script: &str, variables: &str) -> String {
    // The static network spares a DHCP round trip on every boot.
    let shared = format!(
        "BASE_LABEL={}
OVERLAY_LABEL={}
STORAGE_LABEL={}
ADDRESS={GUEST}/{PREFIX_LEN}
GATEWAY={GATEWAY}
DNS={DNS}
MTU={MTU}
GUEST_USER={user}
",
        base::LABEL,
        Disk::Overlay.label(),
        Disk::Storage.label(),
        user = base::USER,
    );
    after_shebang(script, &(shared + variables))
}

/// Boots from the boot root in `dir`, with `script` as the guest's init. The script
/// lives only in memory, so the keys in its variables never reach the boot root.
fn set_root(ctx: &Context, dir: &Path, script: &str, variables: &str) -> Result<()> {
    ctx.share_dir("/dev/root", &base::root(dir))?;
    // libkrun reads the script for the life of the VM, which is the life of this process.
    let init = with_variables(script, variables).leak();
    ctx.add_file("/dev/root", "omvm-init", init.as_bytes(), 0o100700)?;
    ctx.set_init(c"/omvm-init", KERNEL_PARAMS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_follow_the_shebang() {
        assert_eq!(
            after_shebang("#!/bin/sh\nbody\n", "A=1\n"),
            "#!/bin/sh\nA=1\nbody\n"
        );
        for script in [GUEST_INIT, GUEST_BUILD] {
            let script = with_variables(script, "DONE=x\n");
            assert!(script.starts_with("#!/bin/sh\nBASE_LABEL="), "{script}");
            let tail = format!("\nGUEST_USER={}\nDONE=x\n", base::USER);
            assert!(script.contains(&tail), "{script}");
        }
    }
}
