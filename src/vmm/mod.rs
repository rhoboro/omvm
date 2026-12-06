//! The VM worker: the process that runs one VM through libkrun.
//!
//! `lifecycle::start` spawns `omvm __worker DIR FD CONFIG` detached from the terminal.
//! The worker holds the VM's `lease` lock (FD) for its whole life, so the lock
//! being taken means the VM is running. It then:
//!
//! 1. configures a libkrun context: CPUs and memory, optionally nested
//!    virtualization, the boot root over virtio-fs,
//!    the disks over virtio-blk, `/omvm-init` as the guest's init, the guest's
//!    sshd, stop requests and disk freezes over vsock as the `ssh.sock`,
//!    `ctl.sock` and `freeze.sock` Unix sockets, and optionally the host SSH
//!    agent and host [`action`](crate::action)s over vsock;
//! 2. starts host networking ([`net`]) with the configured port forwards, and
//!    attaches a NIC for each private network ([`lan`]);
//! 3. enters the VM. libkrun exits the process when the guest powers off.
//!
//! `lifecycle::stop` asks the guest to power off over `ctl.sock` and, as a last resort,
//! kills the worker that holds the lease.
mod dl;
mod lan;
mod libkrun;
mod net;

use crate::{
    Result, action, base,
    config::PortMapping,
    disk::Disk,
    err,
    guest::{self, Variables},
    vm::{self, Vm},
};
use libkrun::Context;
use net::MTU;
pub use net::NatSubnet;
pub use net::remove_files as remove_nat_files;
pub use net::wait_for_exit as wait_for_nat;
use std::ffi::CStr;
use std::fs::{self, File};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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
/// The crypto self-tests delay every boot by about 40 ms, as in Kata Containers' guests.
const KERNEL_PARAMS: &[&CStr] = &[c"cryptomgr.notests=1"];

/// `executable`, an omvm binary, as the process that runs the VM in `dir`.
pub fn command(executable: &Path, action: &str, dir: &Path) -> Command {
    let mut command = Command::new(executable);
    command.arg(action).arg(dir);
    // libkrun and libkrunfw are dlopen'd by bare soname, so only the loader search
    // path can find them. Scope it to the worker instead of the user's shell. The fallback
    // variable is searched last, so a user's DYLD_LIBRARY_PATH still takes precedence.
    #[cfg(target_os = "macos")]
    command.env(
        "DYLD_FALLBACK_LIBRARY_PATH",
        ["libkrun", "libkrunfw"]
            .map(|formula| format!("{}/{formula}/lib", crate::HOMEBREW))
            .join(":"),
    );
    command
}

/// Entry point of `omvm __worker`. Returns only if the VM failed to start.
pub fn worker(dir: &Path, lease: RawFd, config_dir: &Path) -> Result<()> {
    // The lease must not leak into gvproxy or other helpers: forced stop trusts
    // that only the worker holds it (see lifecycle::kill).
    if lease < 3 || unsafe { libc::fcntl(lease, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(err("missing worker lease"));
    }
    // SAFETY: the launcher transferred ownership of this open descriptor to this process.
    let lease = unsafe { File::from_raw_fd(lease) };
    // For a forced stop (see lifecycle::stop) and release checks (see Vm::worker_is_current).
    lease.set_len(0)?;
    lease.write_all_at(vm::lease_text(std::process::id()).as_bytes(), 0)?;
    run(&Vm::load_dir(dir)?, config_dir)
}

fn run(vm: &Vm, config_dir: &Path) -> Result<()> {
    let subnet = NatSubnet::from_env()?;
    let config = vm.config()?;
    let ctx = Context::new()?;
    ctx.set_resources(config.cpu, config.mem)?;
    ctx.reclaim_free_memory()?;
    if config.nested {
        ctx.enable_nested_virt()?;
    }
    let rescue = vm.rescue().exists();
    // Resolved before attach_nat changes the working directory.
    let agent_socket = (config.ssh_agent && !rescue)
        .then(agent_socket)
        .transpose()?;
    let agent = agent_socket.is_some();
    let actions = config.actions && !rescue;
    // The guest names NICs in the order they are added: the NAT's is eth0.
    let _nat = attach_nat(&ctx, &vm.dir(), &config.ports, subnet)?;

    let mut variables = boot_variables(subnet, &vm.guest_config(), rescue, agent)?;
    if actions {
        variables.extend(action::start(
            vm,
            ACTION_PORT,
            config_dir,
            config.action_timeout,
        )?);
    }
    // A rescue boot leaves the VM's root, and so its names, alone.
    if !rescue {
        variables.extend(lan::start(&ctx, vm)?);
    }
    set_root(&ctx, &vm.dir(), guest::INIT, variables)?;

    // Storage: the guest mounts these by tag and label in /omvm-init.
    for disk in Disk::ALL {
        ctx.add_disk(disk.name(), &disk.path(&vm.dir()), false)?;
    }
    ctx.add_disk("base", &base::disk(&vm.dir()), true)?;
    ctx.map_vsock_port(SSH_PORT, &vm.ssh_socket(), true)?;
    ctx.map_vsock_port(CONTROL_PORT, &vm.control_socket(), true)?;
    ctx.map_vsock_port(FREEZE_PORT, &vm.freeze_socket(), true)?;

    if let Some(socket) = agent_socket {
        ctx.map_vsock_port(AGENT_PORT, &socket, false)?;
    }
    if actions {
        ctx.map_vsock_port(ACTION_PORT, &vm.action_socket(), false)?;
    }
    ctx.start()
}

/// The SSH agent's socket as an absolute path.
fn agent_socket() -> Result<PathBuf> {
    let socket = std::env::var_os("SSH_AUTH_SOCK").ok_or_else(|| {
        err("SSH_AUTH_SOCK is not set; start an SSH agent (this VM uses --ssh-agent)")
    })?;
    Ok(std::path::absolute(socket)?)
}

/// Starts the NAT and attaches its NIC. Returns a guard to keep until the VM is entered.
fn attach_nat(
    ctx: &Context,
    dir: &Path,
    ports: &[PortMapping],
    subnet: NatSubnet,
) -> Result<impl Sized + use<>> {
    const MAC: [u8; 6] = [0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xee];
    let (guard, nic) = net::start(dir, ports, subnet)?;
    ctx.add_net(nic, MAC)?;
    Ok(guard)
}

/// The variables of `/omvm-init` that do not come from `action` or `lan`.
fn boot_variables(
    subnet: NatSubnet,
    guest_config: &Path,
    rescue: bool,
    agent: bool,
) -> Result<Variables> {
    let mut variables = shared_variables(subnet);
    variables.set(guest::OVERLAY_LABEL, Disk::Overlay.label());
    variables.set(guest::STORAGE_LABEL, Disk::Storage.label());
    variables.set(guest::SSH_PORT, SSH_PORT);
    variables.set(guest::CONTROL_PORT, CONTROL_PORT);
    variables.set(guest::FREEZE_PORT, FREEZE_PORT);
    if rescue {
        variables.set(guest::RESCUE, 1);
    }
    if agent {
        variables.set(guest::AGENT_PORT, AGENT_PORT);
    }
    // The keys come with the script, so the guest needs no config mount.
    for (variable, file) in [
        (guest::AUTHORIZED_KEY, "key.pub"),
        (guest::HOST_KEY, "ssh_host_ed25519_key"),
    ] {
        let text = fs::read_to_string(guest_config.join(file))?;
        variables.set(variable, text.trim_end());
    }
    Ok(variables)
}

/// Entry point of `omvm __build`: runs guest/omvm-build to fill the base disk in `dir`.
pub fn builder(dir: &Path) -> Result<()> {
    let subnet = NatSubnet::from_env()?;
    let ctx = Context::new()?;
    ctx.set_resources(2, 1024)?;
    set_root(&ctx, dir, guest::BUILD, build_variables(subnet))?;
    ctx.add_disk("base", &base::disk(dir), false)?;
    let _nat = attach_nat(&ctx, dir, &[], subnet)?;
    ctx.start()
}

fn build_variables(subnet: NatSubnet) -> Variables {
    let mut variables = shared_variables(subnet);
    variables.set(guest::DONE, base::DONE);
    variables
}

/// The variables that both `omvm-init` and `omvm-build` read.
fn shared_variables(subnet: NatSubnet) -> Variables {
    // The static network spares a DHCP round trip on every boot.
    let mut shared = Variables::default();
    shared.set(guest::BASE_LABEL, base::LABEL);
    let address = format!("{}/{}", subnet.guest(), NatSubnet::PREFIX_LEN);
    shared.set(guest::ADDRESS, address);
    shared.set(guest::GATEWAY, subnet.gateway());
    shared.set(guest::DNS, subnet.gateway());
    shared.set(guest::MTU, MTU);
    shared.set(guest::GUEST_USER, base::USER);
    shared
}

/// Boots from the boot root in `dir`, with `script` as the guest's init. The script
/// lives only in memory, so the keys in its variables never reach the boot root.
fn set_root(ctx: &Context, dir: &Path, script: &str, variables: Variables) -> Result<()> {
    ctx.share_dir("/dev/root", &base::root(dir))?;
    // libkrun reads the script for the life of the VM, which is the life of this process.
    let init = variables.after_shebang(script).leak();
    ctx.add_file("/dev/root", "omvm-init", init.as_bytes(), 0o100700)?;
    ctx.set_init(c"/omvm-init", KERNEL_PARAMS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_variables_come_first() {
        let subnet = "192.168.240.0/24".parse().unwrap();
        let script = build_variables(subnet).after_shebang(guest::BUILD);
        assert!(script.starts_with("#!/bin/sh\nBASE_LABEL="), "{script}");
        assert!(
            script.contains(
                "ADDRESS='192.168.240.15/24'\nGATEWAY='192.168.240.2'\nDNS='192.168.240.2'\n"
            ),
            "{script}"
        );
        let tail = format!("\nGUEST_USER='{}'\nDONE='{}'\n", base::USER, base::DONE);
        assert!(script.contains(&tail), "{script}");
    }

    #[test]
    fn the_host_sets_what_the_scripts_read() {
        let subnet = "192.168.240.0/24".parse().unwrap();
        let builder = guest::reads::names(&[guest::reads::BUILDER]);
        assert_eq!(build_variables(subnet).names(), builder);

        let guest_config = crate::scratch("boot-variables");
        for file in ["key.pub", "ssh_host_ed25519_key"] {
            fs::write(guest_config.join(file), "key\n").unwrap();
        }
        for (rescue, agent) in [(false, false), (false, true), (true, false)] {
            let boot = boot_variables(subnet, &guest_config, rescue, agent).unwrap();
            let mut expected = vec![guest::reads::INIT_EVERY_BOOT];
            if rescue {
                expected.push(guest::reads::INIT_RESCUE);
            }
            if agent {
                expected.push(guest::reads::INIT_AGENT);
            }
            assert_eq!(boot.names(), guest::reads::names(&expected));
        }
        fs::remove_dir_all(&guest_config).unwrap();
    }
}
