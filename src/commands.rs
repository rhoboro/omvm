//! One function per CLI subcommand. `main` dispatches here with parsed arguments.
use crate::args::{CreateOptions, ImageChoice, ImageCommand, UpdateOptions};
use crate::config::Config;
use crate::disk::Disk;
use crate::vm::{self, Base, Vm};
use crate::{Result, base, err, guest_script, image, runtime, ssh};
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::num::NonZeroU16;
use std::path::Path;

/// Builds the base, or rebuilds it with current packages.
pub fn init(state: &Path) -> Result<()> {
    let _shared = vm::state_lock(state)?;
    base::build(state)
}

pub fn start(config_dir: &Path, state: &Path, name: &str, rescue: bool) -> Result<()> {
    let guard = vm::lifecycle_lock(state, name)?;
    let vm = Vm::load(state, name)?;
    // Report a broken configuration here rather than in the worker log.
    vm.config()?;
    let init = guest_script::init(config_dir)?;
    runtime::start(&vm, rescue, config_dir)?;
    if !rescue {
        runtime::provision(state, &vm, &init, guard)?;
    }
    print_started(&vm);
    Ok(())
}

pub fn stop(state: &Path, name: &str, force: bool) -> Result<()> {
    let _guard = vm::lifecycle_lock(state, name)?;
    runtime::stop(&Vm::load(state, name)?, force)
}

pub fn delete(state: &Path, name: &str, force: bool) -> Result<()> {
    let _guard = vm::lifecycle_lock(state, name)?;
    remove(&Vm::load(state, name)?, force)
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
        let _guard = vm::lifecycle_lock(state, name)?;
        runtime::start(&vm, false, config_dir)?;
    }
    ssh::proxy(&vm.ssh_socket())
}

pub fn forward(vm: &Vm, port: NonZeroU16) -> Result<i32> {
    require_running(vm)?;
    ssh::forward(vm, port)
}

pub fn run(config_dir: &Path, vm: &Vm, name: &str, args: &[String]) -> Result<i32> {
    let script = guest_script::script(config_dir, name)?;
    require_running(vm)?;
    let mut ssh = ssh::script_command(vm, &script, args, tty());
    Ok(ssh::status_code(ssh.status()?))
}

/// Prints the VM's SSH URL for editors such as Zed.
pub fn url(vm: &Vm) -> Result<()> {
    require_running(vm)?;
    println!("ssh://{}", vm.ssh_alias());
    Ok(())
}

fn remove(vm: &Vm, force: bool) -> Result<()> {
    if vm.running()? {
        if !force {
            return Err(err("VM is running; stop it first or use delete -f"));
        }
        // The disks go away too, so there is nothing for the guest to save.
        runtime::kill(vm)?;
    }
    vm::remove_dir(&vm.dir)
}
/// Stops every running VM and prints its name.
pub fn stop_all(state: &Path, force: bool) -> Result<()> {
    for locked in lock_each(state)? {
        let (vm, _guard) = locked?;
        if vm.running()? {
            runtime::stop(&vm, force)?;
            println!("{}", vm.name());
        }
    }
    Ok(())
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
    for (vm, _guard) in vms {
        remove(&vm, force)?;
        println!("{}", vm.name());
    }
    Ok(())
}

/// Locks each VM as it is reached, skipping VMs deleted meanwhile. The name order
/// prevents deadlocks between callers that hold several locks.
fn lock_each(state: &Path) -> Result<impl Iterator<Item = Result<(Vm, File)>>> {
    Ok(vm::list(state)?.into_iter().filter_map(move |vm| {
        match vm::lifecycle_lock(state, vm.name()) {
            Ok(guard) => Vm::load(state, vm.name()).ok().map(|vm| Ok((vm, guard))),
            Err(e) => Some(Err(e)),
        }
    }))
}
const DEFAULT_OVERLAY_GIB: u32 = 20;

pub fn create(config_dir: &Path, state: &Path, name: &str, options: CreateOptions) -> Result<()> {
    let CreateOptions {
        config,
        storage_gib,
        overlay_gib,
        image,
    } = options;
    if config.ssh_agent {
        ssh::require_agent_keys()?;
    }
    let guard = vm::lifecycle_lock(state, name)?;
    let init = guest_script::init(config_dir)?;
    let shared = vm::state_lock(state)?;
    let image_path = match image {
        ImageChoice::Named(name) => Some(image::find(state, &name)?),
        ImageChoice::None => None,
        ImageChoice::Default => image::find_default(state)?,
    };
    // An image brings its overlay; --overlay then resizes the copy.
    let (base, overlay_resize) = match image_path {
        Some(path) => (Base::Image(path), overlay_gib),
        None => (
            Base::Fresh(
                base::ensure(state)?,
                overlay_gib.unwrap_or(DEFAULT_OVERLAY_GIB),
            ),
            None,
        ),
    };
    let vm = Vm::create(state, name, &config, storage_gib, base)?;
    drop(shared);
    if let Some(size) = overlay_resize {
        Disk::Overlay.resize(&vm.dir, size).map_err(|e| {
            err(format!(
                "{e}\nVM {name} was created from the image; retry with 'omvm update {name} --overlay {size}'"
            ))
        })?;
    }
    runtime::start(&vm, false, config_dir)
        .and_then(|()| runtime::provision(state, &vm, &init, guard))
        .map_err(|e| {
            if !vm.dir.exists() {
                return e;
            }
            err(format!(
                "{e}\nVM {name} was saved; retry with 'omvm start {name}' or remove it with 'omvm delete {name} -f'"
            ))
        })?;
    print_started(&vm);
    Ok(())
}

pub fn image(state: &Path, command: ImageCommand) -> Result<()> {
    match command {
        ImageCommand::Create { vm, image } => {
            let _guard = vm::lifecycle_lock(state, &vm)?;
            let _shared = vm::state_lock(state)?;
            image::save(state, &Vm::load(state, &vm)?, &image)
        }
        ImageCommand::List => {
            let _shared = vm::state_lock(state)?;
            image::list(state)
        }
        ImageCommand::Delete(target) => {
            let _shared = vm::state_lock(state)?;
            match target {
                Some(image) => image::remove(state, &image),
                None => image::remove_all(state),
            }
        }
    }
}

pub fn update(state: &Path, name: &str, options: &UpdateOptions) -> Result<()> {
    let _guard = vm::lifecycle_lock(state, name)?;
    let vm = Vm::load(state, name)?;
    if vm.running()? {
        return Err(err("stop the VM before updating it"));
    }
    let mut config = vm.config()?;
    let old_config = config.text();
    options.apply(&mut config)?;
    for (disk, size) in [
        (Disk::Overlay, options.overlay_gib),
        (Disk::Storage, options.storage_gib),
    ] {
        if let Some(size) = size {
            disk.resize(&vm.dir, size)?;
        }
    }
    if config.text() != old_config {
        vm.save(&config)?;
    }
    println!(
        "{name}: {} vCPU, {} MiB RAM, {} GiB disk, {} GiB overlay, ports {}",
        config.cpu,
        config.mem,
        disk_size_column(Disk::Storage, &vm),
        disk_size_column(Disk::Overlay, &vm),
        config.ports_text()
    );
    Ok(())
}

fn print_started(vm: &Vm) {
    println!("{}: running (ssh {})", vm.name(), vm.ssh_alias());
}
fn require_running(vm: &Vm) -> Result<()> {
    if !vm.running()? {
        return Err(err("VM is stopped; run omvm start first"));
    }
    Ok(())
}
fn tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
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
            "PORTS (127.0.0.1:HOST:GUEST)",
        ]
        .map(String::from),
    ];
    for vm in vm::list(state)? {
        let config = vm.config().ok();
        let column = |text: fn(&Config) -> String| config.as_ref().map_or_else(|| "?".into(), text);
        let status = match &config {
            None => "broken",
            Some(_) if vm.running()? => "running",
            Some(_) => "stopped",
        };
        rows.push([
            vm.name().into(),
            status.into(),
            column(|c| c.cpu.to_string()),
            column(|c| c.mem.to_string()),
            format!(
                "{}/{}",
                disk_size_column(Disk::Storage, &vm),
                disk_size_column(Disk::Overlay, &vm)
            ),
            format!(
                "{}/{}",
                disk_used_column(Disk::Storage, &vm),
                disk_used_column(Disk::Overlay, &vm)
            ),
            column(Config::ports_text),
        ]);
    }
    write_table(&rows)
}
/// Pad columns for a terminal; keep tab-separated fields for scripts.
fn write_table<const N: usize>(rows: &[[String; N]]) -> Result<()> {
    let mut out = io::stdout().lock();
    if !out.is_terminal() {
        for row in rows {
            writeln!(out, "{}", row.join("\t"))?;
        }
        return Ok(());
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
fn disk_size_column(disk: Disk, vm: &Vm) -> String {
    disk.capacity_gib(&vm.dir)
        .map_or_else(|_| "?".into(), |size| size.to_string())
}
fn disk_used_column(disk: Disk, vm: &Vm) -> String {
    disk.used_bytes(&vm.dir).map_or_else(
        |_| "?".into(),
        |bytes| format!("{:.1}", bytes as f64 / f64::from(1 << 30)),
    )
}
/// Copies recursively between the host and an absolute guest path.
pub fn copy(state: &Path, src: &str, dst: &str) -> Result<i32> {
    let CopyPaths {
        name,
        host,
        guest,
        upload,
    } = CopyPaths::parse(src, dst)?;
    let vm = Vm::load(state, name)?;
    require_running(&vm)?;
    let mut scp = ssh::scp(&vm, host, guest, upload);
    Ok(ssh::status_code(scp.status()?))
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
    arg.split_once(':').filter(|(name, _)| vm::name_ok(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    /// A state directory with the stopped VMs a and b.
    fn two_vms(name: &str) -> PathBuf {
        let state = vm::scratch(name);
        fs::create_dir(state.join(".locks")).unwrap();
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
    fn stop_all_locks_one_vm_at_a_time() {
        let state = two_vms("stop-all");
        // Neither a's state nor b's lock can be read: the error tells which came first.
        std::os::unix::fs::symlink("lease", state.join("a/lease")).unwrap();
        fs::create_dir(state.join(".locks/b")).unwrap();
        let expected = Vm::load(&state, "a").unwrap().running().unwrap_err();
        let error = stop_all(&state, false).unwrap_err();
        assert_eq!(error.to_string(), expected.to_string());
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn delete_all_keeps_every_vm_if_one_starts_meanwhile() {
        let state = two_vms("delete-all");
        let b = Vm::load(&state, "b").unwrap();
        let starting = vm::lifecycle_lock(&state, "b").unwrap();
        std::thread::scope(|scope| {
            let delete = scope.spawn(|| delete_all(&state, false).map_err(|e| e.to_string()));
            // Let it reach b's lock before b starts.
            std::thread::sleep(Duration::from_millis(100));
            let lease = b.lease().unwrap().unwrap();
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
