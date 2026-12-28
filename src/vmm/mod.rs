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
//! 2. optionally starts the NAT ([`nat`]) with the configured port forwards, and
//!    attaches a NIC for each private network ([`lan`]);
//! 3. enters the VM. libkrun exits the process when the guest powers off.
//!
//! `lifecycle::stop` asks the guest to power off over `ctl.sock` and, as a last resort,
//! kills the worker that holds the lease. `SIGTERM` to the worker makes the same request.
mod agent;
mod lan;
mod nat;

use crate::{
    Result, action, base,
    disk::Disk,
    err,
    guest::{self, Variables},
    vm::{self, Vm},
};
pub use nat::NatSubnet;
pub use nat::remove_files as remove_nat_files;
pub use nat::wait_for_exit as wait_for_nat;
pub use nat::worker as nat_worker;
use omvm_libkrun::Context;
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

/// Jumbo MTU reduces the per-frame cost on the NAT and private networks.
const MTU: u16 = 65520;
/// Guest vsock port relayed to the host's `SSH_AUTH_SOCK` by [`agent`].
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
/// How long the worker waits for the guest to accept the stop request after `SIGTERM`.
const TERM_REPLY_TIMEOUT: Duration = Duration::from_secs(1);

/// `executable`, an omvm binary, as the process that runs the VM in `dir`.
pub fn command(executable: &Path, action: &str, dir: &Path) -> Command {
    let mut command = Command::new(executable);
    command.arg(action).arg(dir);
    // libkrun and libkrunfw are dlopen'd by bare soname, so only the loader search
    // path can find them. Scope it to the worker instead of the user's shell. The fallback
    // variable is searched last, so a user's DYLD_LIBRARY_PATH still takes precedence.
    // libkrun@1 and libkrunfw@5 from rhoboro/tap stay on the ABI omvm uses when the
    // libkrun formula moves to 2.x and libkrunfw to 6.x.
    #[cfg(target_os = "macos")]
    command.env(
        "DYLD_FALLBACK_LIBRARY_PATH",
        ["libkrun@1", "libkrun", "libkrunfw@5", "libkrunfw"]
            .map(|formula| format!("{}/{formula}/lib", crate::HOMEBREW))
            .join(":"),
    );
    command
}

/// Entry point of `omvm __worker`. Returns only if the VM failed to start.
pub fn worker(dir: &Path, lease: RawFd, config_dir: &Path) -> Result<()> {
    // The lease must not leak into NAT or other helpers: forced stop trusts
    // that only the worker holds it (see lifecycle::kill).
    if lease < 3 || unsafe { libc::fcntl(lease, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(err("missing worker lease"));
    }
    // SAFETY: the launcher transferred ownership of this open descriptor to this process.
    let lease = unsafe { File::from_raw_fd(lease) };
    // For a forced stop (see lifecycle::kill) and release checks (see Vm::worker_is_current).
    // The launcher has emptied the lease (see WorkerLease::prepare_worker_fd).
    lease.write_all_at(vm::lease_text(std::process::id()).as_bytes(), 0)?;
    // Pin this worker's binary in `<state>/.bin/` while the VM runs so sweeps keep it.
    let _binary_pin = std::env::current_exe().ok().and_then(|exe| {
        let file = File::open(exe).ok()?;
        file.lock_shared().ok()?;
        Some(file)
    });
    let vm = Vm::load_dir(dir)?;
    stop_on_term(vm.ssh_socket(), vm.control_socket())?;
    run(&vm, config_dir)
}

/// Turns `SIGTERM` into a stop request on `control`, so the guest writes back its page
/// cache before powering off. On macOS, `loginwindow` sends it to a worker started over
/// an app's SSH connection when the app quits while it is off under App Background
/// Activity, and logout and shutdown send it too. Exits at once, as `SIGTERM` would,
/// if the guest does not accept the request, such as while it boots. Removes `ssh` first,
/// so that new connections wait for the next start. Call before starting any thread: each
/// inherits the blocked `SIGTERM`.
fn stop_on_term(ssh: PathBuf, control: PathBuf) -> Result<()> {
    // SAFETY: sigemptyset and sigaddset initialize the set before it is read.
    let set = unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        set
    };
    // SAFETY: the set is initialized and the old mask is not requested.
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc).into());
    }
    thread::Builder::new()
        .name("omvm-term".into())
        .spawn(move || {
            let mut signal = 0;
            // SAFETY: the set is initialized and signal is a valid out pointer.
            unsafe { libc::sigwait(&set, &mut signal) };
            let _ = fs::remove_file(&ssh);
            if !request_stop(&control) {
                // SAFETY: _exit skips the exit handlers, which libkrun's threads may race.
                unsafe { libc::_exit(128 + libc::SIGTERM) };
            }
        })?;
    Ok(())
}

/// Asks the guest's bootstrap to power off, as `lifecycle::stop` does.
fn request_stop(control: &Path) -> bool {
    let mut reply = [0; guest::STOP_ACCEPTED.len()];
    UnixStream::connect(control)
        .and_then(|mut stream| {
            crate::sys::set_read_timeout(&stream, TERM_REPLY_TIMEOUT)?;
            stream.read_exact(&mut reply)
        })
        .is_ok_and(|()| &reply == guest::STOP_ACCEPTED)
}

fn run(vm: &Vm, config_dir: &Path) -> Result<()> {
    let config = vm.config()?;
    let subnet = config.nat.then(NatSubnet::from_env).transpose()?;
    let rescue = vm.rescue().exists();
    let agent_socket = (config.ssh_agent && !rescue)
        .then(agent_socket)
        .transpose()?;
    let agent = agent_socket.is_some();
    let actions = config.actions && !rescue;
    // Bind NAT ports in parallel with libkrun setup.
    let nat = subnet
        .map(|subnet| nat::launch(&vm.dir(), &config, subnet))
        .transpose()?;

    let ctx = Context::new()?;
    ctx.set_resources(config.cpu, config.mem)?;
    ctx.reclaim_free_memory()?;
    if config.nested {
        ctx.enable_nested_virt()?;
    }

    // Without an ownership record, only the current subnet's DNS line is recognized.
    // An invalid OMVM_NAT_SUBNET is ignored when NAT is off.
    let dns = subnet
        .or_else(|| NatSubnet::from_env().ok())
        .map(NatSubnet::gateway);
    let mut variables = boot_variables(subnet, dns, &vm.guest_config(), rescue, agent)?;
    if actions {
        variables.extend(action::start(
            vm,
            ACTION_PORT,
            config_dir,
            config.action_timeout,
        )?);
    }

    // Storage: the guest mounts these by tag and label in /omvm-init.
    for disk in Disk::ALL {
        ctx.add_disk(disk.name(), &disk.path(&vm.dir()), false)?;
    }
    ctx.add_disk("base", &base::disk(&vm.dir()), true)?;
    ctx.map_vsock_port(SSH_PORT, &vm.ssh_socket(), true)?;
    ctx.map_vsock_port(CONTROL_PORT, &vm.control_socket(), true)?;
    ctx.map_vsock_port(FREEZE_PORT, &vm.freeze_socket(), true)?;

    if let Some(host) = agent_socket {
        agent::serve(&vm.agent_socket(), host)?;
        ctx.map_vsock_port(AGENT_PORT, &vm.agent_socket(), false)?;
    }
    if actions {
        ctx.map_vsock_port(ACTION_PORT, &vm.action_socket(), false)?;
    }

    // The guest names NICs in the order they are added: the NAT's is eth0.
    let _nat = nat.map(|nat| nat.connect(&ctx)).transpose()?;
    // A rescue boot leaves the VM's root, and so its names, alone.
    if !rescue {
        variables.extend(lan::start(&ctx, vm)?);
    }
    set_root(&ctx, &vm.dir(), guest::INIT, variables)?;
    ctx.start()
}

/// The SSH agent's socket as an absolute path.
fn agent_socket() -> Result<PathBuf> {
    let socket = std::env::var_os("SSH_AUTH_SOCK").ok_or_else(|| {
        err("SSH_AUTH_SOCK is not set; start an SSH agent (this VM uses --ssh-agent)")
    })?;
    Ok(std::path::absolute(socket)?)
}

/// The variables of `/omvm-init` that do not come from `action` or `lan`. `dns` is
/// the NAT's DNS address, set even without NAT.
fn boot_variables(
    subnet: Option<NatSubnet>,
    dns: Option<Ipv4Addr>,
    guest_config: &Path,
    rescue: bool,
    agent: bool,
) -> Result<Variables> {
    let mut variables = shared_variables(subnet);
    if let (None, Some(dns)) = (subnet, dns) {
        variables.set(guest::DNS, dns);
    }
    variables.set(guest::STAGE, guest::STAGE_DIR);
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
    let nat = nat::launch(dir, &crate::config::Config::default(), subnet)?;
    let ctx = Context::new()?;
    ctx.set_resources(2, 1024)?;
    set_root(&ctx, dir, guest::BUILD, build_variables(subnet))?;
    ctx.add_disk("base", &base::disk(dir), false)?;
    let _nat = nat.connect(&ctx)?;
    ctx.start()
}

fn build_variables(subnet: NatSubnet) -> Variables {
    let mut variables = shared_variables(Some(subnet));
    variables.set(guest::DONE, base::DONE);
    variables
}

/// The variables that both `omvm-init` and `omvm-build` read.
fn shared_variables(subnet: Option<NatSubnet>) -> Variables {
    let mut shared = Variables::default();
    shared.set(guest::BASE_LABEL, base::LABEL);
    if let Some(subnet) = subnet {
        // The static network spares a DHCP round trip on every boot.
        let address = format!("{}/{}", subnet.guest(), subnet.subnet().prefix);
        shared.set(guest::ADDRESS, address);
        shared.set(guest::GATEWAY, subnet.gateway());
        shared.set(guest::DNS, subnet.gateway());
    }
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
        let dns = Some(subnet.gateway());
        for (subnet, dns, rescue, agent) in [
            (Some(subnet), dns, false, false),
            (Some(subnet), dns, false, true),
            (Some(subnet), dns, true, false),
            (None, dns, false, false),
            (None, None, false, false),
            (None, dns, true, false),
        ] {
            let boot = boot_variables(subnet, dns, &guest_config, rescue, agent).unwrap();
            let mut expected = vec![guest::reads::INIT_EVERY_BOOT];
            if subnet.is_some() {
                expected.push(guest::reads::INIT_NAT);
            } else if dns.is_some() {
                expected.push(guest::reads::INIT_DNS);
            }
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
