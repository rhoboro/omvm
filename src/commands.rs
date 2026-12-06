//! One function per CLI subcommand. `main` dispatches here with parsed arguments.
use crate::args::{CreateOptions, Flags, ImageChoice, ImageCommand, NetworkCommand};
use crate::config::Config;
use crate::disk::Disk;
use crate::network::{self, Change, Networks, Subnet};
use crate::vm::{self, Base, NewVm, Vm};
use crate::vmm::{self, NatSubnet};
use crate::{Result, atomic_dir, base, err, guest_script, image, lifecycle, lock, name, ssh};
use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

const DEFAULT_OVERLAY_GIB: u32 = 20;

/// Builds the base, or rebuilds it with current packages.
pub fn init(state: &Path) -> Result<()> {
    let shared = lock::state(state)?;
    base::build(state, &shared)
}

pub fn create(config_dir: &Path, state: &Path, name: &str, options: CreateOptions) -> Result<()> {
    let CreateOptions {
        config,
        storage_gib,
        overlay_gib,
        image,
        networks,
    } = options;
    if config.ssh_agent {
        ssh::require_agent_keys()?;
    }
    let guard = lock::lifecycle(state, name)?;
    let new_vm = NewVm::new(state, name, &guard)?;
    if !networks.is_empty() {
        Networks::load(state)?.check_join(name, &networks)?;
    }
    let init = guest_script::init(config_dir)?;
    let shared = lock::state(state)?;
    let image_path = match image {
        ImageChoice::Named(name) => Some(image::find(state, &name, &shared)?),
        ImageChoice::None => None,
        ImageChoice::Default => image::find_default(state, &shared)?,
    };
    let base = match image_path {
        Some(path) => Base::Image(path, overlay_gib),
        None => Base::Fresh(
            base::ensure(state, &shared)?,
            overlay_gib.unwrap_or(DEFAULT_OVERLAY_GIB),
        ),
    };
    let vm = new_vm.create(&config, storage_gib, base, &guard, &shared)?;
    drop(shared);
    let mut change = None;
    if !networks.is_empty() {
        // A VM off its networks is not what was asked for, and it has never run.
        match join(state, name, &networks) {
            Ok(joined) => change = joined,
            Err(e) => {
                atomic_dir::remove(&vm.dir())?;
                return Err(e);
            }
        }
    }
    let started = lifecycle::start(&vm, false, config_dir, &guard)
        .and_then(|()| lifecycle::provision(state, &vm, &init, guard))
        .map(|()| network::sync::record_boot(state, &vm))
        .map_err(|e| {
            if !vm.dir().exists() {
                return e;
            }
            err(format!(
                "{e}\nVM {name} was saved; retry with 'omvm start {name}' or remove it with 'omvm delete {name} -f'"
            ))
        });
    // The VMs on its networks learn its name even if it failed to start.
    let synced = change.map_or(Ok(()), |change| change.sync(state));
    started?;
    print_started(&vm);
    synced
}

/// Puts VM `name` on exactly `nets`. Returns None if that changes nothing.
fn join(state: &Path, name: &str, nets: &[String]) -> Result<Option<Change>> {
    let applied = |vm: &str| network::sync::applied(state, vm);
    let change = Networks::change(state, |networks| networks.set(name, nets, applied))?;
    Ok((change.after != change.before).then_some(change))
}

pub fn start(config_dir: &Path, state: &Path, name: &str, rescue: bool) -> Result<()> {
    let guard = lock::lifecycle(state, name)?;
    let vm = Vm::load(state, name)?;
    // Report a broken configuration here rather than in the worker log.
    vm.config()?;
    let init = guest_script::init(config_dir)?;
    lifecycle::start(&vm, rescue, config_dir, &guard)?;
    if !rescue {
        lifecycle::provision(state, &vm, &init, guard)?;
        network::sync::record_boot(state, &vm);
    }
    print_started(&vm);
    Ok(())
}

pub fn stop(state: &Path, name: &str, force: bool) -> Result<()> {
    let guard = lock::lifecycle(state, name)?;
    lifecycle::stop(&Vm::load(state, name)?, force, &guard)
}

/// Stops every running VM and prints its name.
pub fn stop_all(state: &Path, force: bool) -> Result<()> {
    for locked in lock_each(state)? {
        let (vm, guard) = locked?;
        if vm.running()? {
            lifecycle::stop(&vm, force, &guard)?;
            println!("{}", vm.name());
        }
    }
    Ok(())
}

pub fn update(state: &Path, name: &str, options: &Flags) -> Result<()> {
    let guard = lock::lifecycle(state, name)?;
    let vm = Vm::load(state, name)?;
    if vm.running()? {
        return Err(err("stop the VM before updating it"));
    }
    let mut config = vm.config()?;
    let old_config = config.text();
    // Before anything is saved, so invalid settings or networks change nothing.
    options.apply(&mut config)?;
    let change = match options.networks() {
        Some(nets) => join(state, name, nets)?,
        None => None,
    };
    let updated = update_settings(state, &vm, options, &config, &old_config, &guard);
    drop(guard);
    let synced = change.map_or(Ok(()), |change| change.sync(state));
    updated?;
    synced
}

/// Resizes the stopped VM's disks and saves `config` if its text differs from
/// `old_config`.
fn update_settings(
    state: &Path,
    vm: &Vm,
    options: &Flags,
    config: &Config,
    old_config: &str,
    guard: &lock::LifecycleGuard,
) -> Result<()> {
    let mut resized = Vec::new();
    for (disk, size) in options.resizes() {
        if disk
            .resize(&vm.dir(), size, guard)
            .map_err(|e| with_applied(format!("resize {}: {e}", disk.name()), &resized))?
        {
            // The rename has committed even if syncing the directory now fails.
            resized.push((disk, size));
            #[cfg(target_os = "linux")]
            std::fs::File::open(vm.dir())
                .and_then(|dir| dir.sync_all())
                .map_err(|e| with_applied(format!("sync the VM directory: {e}"), &resized))?;
        }
    }
    if config.text() != old_config {
        vm.save(config)
            .map_err(|e| with_applied(format!("save VM config: {e}"), &resized))?;
    }
    println!(
        "{}: {} vCPU, {} MiB RAM, {} GiB disk, {} GiB overlay, ports {}, networks {}",
        vm.name(),
        config.cpu,
        config.mem,
        disk_columns(Disk::Storage, vm).0,
        disk_columns(Disk::Overlay, vm).0,
        config.ports_text(),
        networks_text(&Networks::load(state)?, vm.name()),
    );
    Ok(())
}

/// The networks of VM `name`, or - for none.
fn networks_text(networks: &Networks, name: &str) -> String {
    let names: Vec<&str> = networks.of(name).map(|m| m.net.as_str()).collect();
    if names.is_empty() {
        return "-".into();
    }
    names.join(",")
}

fn with_applied(message: String, resized: &[(Disk, u32)]) -> Box<dyn Error> {
    if resized.is_empty() {
        return err(message);
    }
    let disks = resized
        .iter()
        .map(|&(disk, size)| format!("{}={size} GiB", disk.name()))
        .collect::<Vec<_>>()
        .join(", ");
    err(format!("{message}\nApplied before failure: {disks}"))
}

pub fn list(state: &Path) -> Result<()> {
    let mut rows = vec![
        [
            "NAME",
            "STATE",
            "CPU",
            "MEM(MiB)",
            "DISK/OVERLAY(GiB)",
            "USED(GiB)",
            "SSH-AGENT",
            "ACTIONS",
            "PORTS (127.0.0.1:HOST:GUEST[/udp])",
            "NETWORKS",
        ]
        .map(String::from),
    ];
    let networks = Networks::load(state);
    for vm in vm::list(state)? {
        let config = vm.config().ok();
        let column = |text: fn(&Config) -> String| config.as_ref().map_or_else(|| "?".into(), text);
        let status = match &config {
            None => "broken",
            Some(_) if vm.running()? => "running",
            Some(_) => "stopped",
        };
        let (storage_size, storage_used) = disk_columns(Disk::Storage, &vm);
        let (overlay_size, overlay_used) = disk_columns(Disk::Overlay, &vm);
        rows.push([
            vm.name().into(),
            status.into(),
            column(|c| c.cpu.to_string()),
            column(|c| c.mem.to_string()),
            format!("{storage_size}/{overlay_size}"),
            format!("{storage_used}/{overlay_used}"),
            column(|c| if c.ssh_agent { "on" } else { "off" }.into()),
            column(|c| if c.actions { "on" } else { "off" }.into()),
            column(Config::ports_text),
            networks
                .as_ref()
                .map_or_else(|_| "?".into(), |n| networks_text(n, vm.name())),
        ]);
    }
    write_table(&rows)
}

pub fn network(state: &Path, command: NetworkCommand) -> Result<()> {
    match command {
        NetworkCommand::Create { name, subnet } => {
            let nat = NatSubnet::from_env()?;
            let nat = Subnet::new(nat.network(), NatSubnet::PREFIX_LEN);
            let mut created = None;
            Networks::change(state, |networks| {
                created = Some(networks.create(&name, subnet, nat)?);
                Ok(())
            })?;
            println!("{name}: {}", created.expect("created"));
        }
        NetworkCommand::List => {
            let mut rows = vec![["NAME", "SUBNET"].map(String::from)];
            for (name, subnet) in Networks::load(state)?.subnets {
                rows.push([name, subnet.to_string()]);
            }
            write_table(&rows)?;
        }
        NetworkCommand::Inspect(name) => {
            let networks = Networks::load(state)?;
            let subnet = networks.subnet(&name)?;
            println!("{name}: {subnet}");
            let mut rows = vec![["VM", "IP", "MAC", "STATUS"].map(String::from)];
            for m in networks.members.iter().filter(|m| m.net == name) {
                let status = match Vm::load(state, &m.vm) {
                    Ok(vm) if vm.running()? => "running",
                    Ok(_) => "stopped",
                    Err(_) => "missing",
                };
                rows.push([
                    m.vm.clone(),
                    m.ip.to_string(),
                    network::mac_text(network::mac(m.ip)),
                    status.into(),
                ]);
            }
            write_table(&rows)?;
        }
        NetworkCommand::Delete(name) => {
            Networks::change(state, |networks| networks.delete(&name))?;
        }
    }
    Ok(())
}

/// The generated SSH config's `ProxyCommand` starts a stopped VM.
pub fn ssh(vm: &Vm) -> Result<i32> {
    Ok(ssh::status_code(ssh::command(vm, tty()).status()?))
}

/// `ProxyCommand` of the generated SSH config: starts the VM if it is stopped,
/// without init.sh, then relays stdio to the guest's sshd.
pub fn proxy(state: &Path, config_dir: &Path, name: &str) -> Result<()> {
    let vm = Vm::load(state, name)?;
    if !vm.running()? {
        let guard = lock::lifecycle(state, name)?;
        lifecycle::start(&vm, false, config_dir, &guard)?;
        drop(guard);
        // Its own SSH connection, which uses none of this command's stdio.
        network::sync::record_boot(state, &vm);
    }
    ssh::relay_guest(&vm.ssh_socket())
}

/// Copies recursively between the host and an absolute guest path.
pub fn copy(state: &Path, src: &str, dst: &str) -> Result<i32> {
    let CopyPaths {
        name,
        host,
        guest,
        upload,
    } = CopyPaths::parse(src, dst)?;
    let mut scp = ssh::scp(&Vm::load(state, name)?, host, guest, upload);
    Ok(ssh::status_code(scp.status()?))
}

pub fn run(config_dir: &Path, vm: &Vm, name: &str, args: &[String]) -> Result<i32> {
    let script = guest_script::script(config_dir, name)?;
    let mut ssh = guest_script::command(vm, &script, args, tty());
    Ok(ssh::status_code(ssh.status()?))
}

pub fn image(state: &Path, command: ImageCommand) -> Result<()> {
    match command {
        ImageCommand::Create { vm, image } => {
            let guard = lock::lifecycle(state, &vm)?;
            let shared = lock::state(state)?;
            image::save(state, &Vm::load(state, &vm)?, &image, &guard, &shared)
        }
        ImageCommand::List => {
            let shared = lock::state(state)?;
            for name in image::names(state, &shared)? {
                println!("{name}");
            }
            Ok(())
        }
        ImageCommand::Delete(target) => {
            let shared = lock::state(state)?;
            match target {
                Some(image) => image::remove(state, &image, &shared),
                None => image::remove_all(state, &shared),
            }
        }
    }
}

pub fn delete(state: &Path, name: &str, force: bool) -> Result<()> {
    let guard = lock::lifecycle(state, name)?;
    let change = remove(state, &Vm::load(state, name)?, force, &guard)?;
    drop(guard);
    change.map_or(Ok(()), |change| change.sync(state))
}

/// Deletes every VM and prints each name. Without `force`, deletes nothing if any VM is running.
pub fn delete_all(state: &Path, force: bool) -> Result<()> {
    // Hold every lock, so that no VM starts after the check.
    let vms = lock_each(state)?.collect::<Result<Vec<_>>>()?;
    if !force {
        let mut running = vec![];
        for (vm, _) in &vms {
            if vm.running()? {
                running.push(vm.name());
            }
        }
        if !running.is_empty() {
            return Err(err(format!(
                "running VMs: {}; stop them first or use delete --all -f",
                running.join(", ")
            )));
        }
    }
    let mut change: Option<Change> = None;
    for (vm, guard) in vms {
        if let Some(removed) = remove(state, &vm, force, &guard)? {
            change = Some(match change {
                Some(change) => change.then(removed),
                None => removed,
            });
        }
        println!("{}", vm.name());
    }
    // Every lock is released.
    change.map_or(Ok(()), |change| change.sync(state))
}

/// Takes the stopped VM off its networks before deleting it, so they never list a VM
/// that does not exist. Returns the change to the networks, if any.
fn remove(
    state: &Path,
    vm: &Vm,
    force: bool,
    guard: &lock::LifecycleGuard,
) -> Result<Option<Change>> {
    if vm.running()? {
        if !force {
            return Err(err("VM is running; stop it first or use delete -f"));
        }
        // The disks go away too, so there is nothing for the guest to save.
        lifecycle::kill(vm, guard)?;
    } else {
        vmm::wait_for_nat(&vm.dir())?;
    }
    // Only this VM's lifecycle lock guards its networks, so other VMs' changes need not
    // be waited for unless it has some.
    let change = if Networks::load(state)?.of(vm.name()).next().is_some() {
        join(state, vm.name(), &[])?
    } else {
        None
    };
    atomic_dir::remove(&vm.dir())?;
    Ok(change)
}

/// Locks each VM as it is reached, skipping VMs deleted meanwhile. The name order
/// prevents deadlocks between callers that hold several locks.
fn lock_each(state: &Path) -> Result<impl Iterator<Item = Result<(Vm, lock::LifecycleGuard)>>> {
    Ok(vm::list(state)?
        .into_iter()
        .filter_map(move |vm| match lock::lifecycle(state, vm.name()) {
            Ok(guard) => Vm::load(state, vm.name()).ok().map(|vm| Ok((vm, guard))),
            Err(e) => Some(Err(e)),
        }))
}

fn print_started(vm: &Vm) {
    println!("{}: running (ssh {})", vm.name(), vm.ssh_alias());
}

fn tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Pad columns for a terminal; keep tab-separated fields for scripts.
fn write_table<const N: usize>(rows: &[[String; N]]) -> Result<()> {
    let mut out = io::stdout().lock();
    if !out.is_terminal() {
        let mut out = io::BufWriter::new(out);
        for row in rows {
            writeln!(out, "{}", row.join("\t"))?;
        }
        return out.flush().map_err(Into::into);
    }
    let widths: [usize; N] =
        std::array::from_fn(|i| rows.iter().map(|row| row[i].len()).max().unwrap_or(0));
    for row in rows {
        let cells: Vec<_> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        writeln!(out, "{}", cells.join("   ").trim_end())?;
    }
    Ok(())
}

fn disk_columns(disk: Disk, vm: &Vm) -> (String, String) {
    match disk.usage(&vm.dir()) {
        Ok((size, bytes)) => (
            size.map_or_else(|| "?".into(), |size| size.to_string()),
            format!("{:.1}", bytes as f64 / f64::from(1 << 30)),
        ),
        Err(_) => ("?".into(), "?".into()),
    }
}

#[derive(Debug, PartialEq)]
struct CopyPaths<'a> {
    name: &'a str,
    host: &'a str,
    guest: &'a str,
    upload: bool,
}

impl<'a> CopyPaths<'a> {
    fn parse(src: &'a str, dst: &'a str) -> Result<Self> {
        let (name, host, guest, upload) = match (guest_path(src), guest_path(dst)) {
            (None, Some((name, guest))) => (name, src, guest, true),
            (Some((name, guest)), None) => (name, dst, guest, false),
            _ => return Err(err("cp requires exactly one NAME:PATH")),
        };
        if !guest.starts_with('/') {
            return Err(err("guest path must be absolute"));
        }
        Ok(Self {
            name,
            host,
            guest,
            upload,
        })
    }
}

/// Splits NAME:PATH; host paths containing ':' can be written as ./PATH.
fn guest_path(arg: &str) -> Option<(&str, &str)> {
    arg.split_once(':').filter(|(name, _)| name::ok(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::fs::File;
    use std::path::PathBuf;
    use std::time::Duration;

    /// A state directory with the stopped VMs a and b.
    fn two_vms(name: &str) -> PathBuf {
        let state = crate::scratch(name);
        fs::create_dir(state.join(lock::DIR)).unwrap();
        for vm in ["a", "b"] {
            fs::create_dir(state.join(vm)).unwrap();
            fs::write(state.join(vm).join("config"), "").unwrap();
        }
        state
    }

    #[test]
    fn cp_takes_one_absolute_guest_path() {
        let copy = |name, host, guest, upload| CopyPaths {
            name,
            host,
            guest,
            upload,
        };
        assert_eq!(
            CopyPaths::parse("./a:b", "vm:/x").unwrap(),
            copy("vm", "./a:b", "/x", true)
        );
        assert_eq!(
            CopyPaths::parse("vm:/x:y", "dir").unwrap(),
            copy("vm", "dir", "/x:y", false)
        );
        for (src, dst, error) in [
            ("a", "b", "exactly one"),
            ("vm:/x", "vm:/y", "exactly one"),
            ("../vm:/x", "dir", "exactly one"),
            ("vm:x", "dir", "absolute"),
            ("vm:", "dir", "absolute"),
        ] {
            let e = CopyPaths::parse(src, dst).unwrap_err().to_string();
            assert!(e.contains(error), "{src} {dst}: {e}");
        }
    }

    #[test]
    fn disk_columns_distinguish_missing_images_from_invalid_capacities() {
        let state = two_vms("disk-columns");
        let vm = Vm::load(&state, "a").unwrap();
        let disk = Disk::Overlay;
        let columns = |size: &str, used: &str| (size.to_owned(), used.to_owned());
        assert_eq!(disk_columns(disk, &vm), columns("?", "?"));
        let file = File::create(disk.path(&vm.dir())).unwrap();
        assert_eq!(disk_columns(disk, &vm), columns("?", "0.0"));
        file.set_len(1 << 30).unwrap();
        assert_eq!(disk_columns(disk, &vm), columns("1", "0.0"));
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn stop_all_locks_one_vm_at_a_time() {
        let state = two_vms("stop-all");
        // Neither a's state nor b's lock can be read: the error tells which came first.
        std::os::unix::fs::symlink("lease", state.join("a/lease")).unwrap();
        fs::create_dir(state.join(lock::DIR).join("b")).unwrap();
        let expected = Vm::load(&state, "a").unwrap().running().unwrap_err();
        let error = stop_all(&state, false).unwrap_err();
        assert_eq!(error.to_string(), expected.to_string());
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn delete_all_keeps_every_vm_if_one_starts_meanwhile() {
        let state = two_vms("delete-all");
        let b = Vm::load(&state, "b").unwrap();
        let starting = lock::lifecycle(&state, "b").unwrap();
        std::thread::scope(|scope| {
            let delete = scope.spawn(|| delete_all(&state, false).map_err(|e| e.to_string()));
            // Let it reach b's lock before b starts.
            std::thread::sleep(Duration::from_millis(100));
            let lease = b.lease(&starting).unwrap().unwrap();
            drop(starting);
            let error = delete.join().unwrap().unwrap_err();
            assert!(error.starts_with("running VMs: b;"), "{error}");
            lease.unlock().unwrap();
        });
        assert!(state.join("a").exists() && state.join("b").exists());
        delete_all(&state, false).unwrap();
        assert!(vm::list(&state).unwrap().is_empty());
        fs::remove_dir_all(&state).unwrap();
    }
}
