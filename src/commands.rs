//! Coordinate VM changes and the locks they require.
mod display;
mod remote;

use crate::args::{CreateOptions, ImageChoice, ImageCommand, NetworkCommand, VmFlags};
use crate::config::Config;
use crate::disk::Disk;
use crate::network::{self, Change};
use crate::vm::{self, Base, NewVm, Vm};
use crate::vmm::{self, NatSubnet};
use crate::{
    Result, atomic_dir, base, err, guest_script, image, lifecycle, lock, parallel, ssh, transfer,
};
pub use display::list;
pub use remote::{copy, exec, proxy, run, ssh, stats};
use std::error::Error;
use std::path::Path;
use std::process::Stdio;

/// Builds the base, or rebuilds it with current packages.
pub fn init(state: &Path) -> Result<()> {
    let shared = lock::state(state)?;
    base::build(state, &shared)
}

pub fn create(config_dir: &Path, state: &Path, name: &str, options: CreateOptions) -> Result<()> {
    if options.config.ssh_agent {
        ssh::require_agent_keys()?;
    }
    let guard = lock::lifecycle(state, name)?;
    let new_vm = NewVm::new(state, name, &guard)?;
    if !options.networks.is_empty() {
        network::load(state)?.check_join(name, &options.networks)?;
    }
    let init = guest_script::init(config_dir)?;
    let vm = {
        let shared = lock::state(state)?;
        let base = resolve_base(state, options.image, options.overlay_gib, &shared)?;
        new_vm.create(&options.config, options.storage_gib, base, &guard, &shared)?
    };
    let change = join_new(&vm, &options.networks)?;
    let claimed = lifecycle::start_and_claim(&vm, config_dir, &init, guard);
    // Before init.sh, which may run long. The VMs on its networks learn its name even
    // if it failed to start.
    let synced = change.map_or(Ok(()), |change| change.sync(state));
    let started = claimed.and_then(|provision| provision.map_or(Ok(()), lifecycle::Provision::run));
    if let Err(mut e) = started {
        if vm.dir().exists() {
            e = err(format!(
                "{e}\nVM {name} was saved; retry with 'omvm start {name}' or remove it with 'omvm delete {name} -f'"
            ));
        }
        return Err(match synced {
            Ok(()) => e,
            Err(synced) => err(format!("{e}\n{synced}")),
        });
    }
    print_started(&vm);
    synced
}

fn resolve_base(
    state: &Path,
    choice: ImageChoice,
    overlay_gib: Option<u32>,
    shared: &lock::StateGuard,
) -> Result<Base> {
    let image = match choice {
        ImageChoice::Named(name) => Some(image::find(state, &name, shared)?),
        ImageChoice::None => None,
        ImageChoice::Default => image::find_default(state, shared)?,
    };
    Ok(match image {
        Some(path) => Base::Image(path, overlay_gib),
        None => Base::Fresh(
            base::ensure(state, shared)?,
            overlay_gib.unwrap_or(Disk::Overlay.default_gib()),
        ),
    })
}

/// Before the first boot, a failed join can still undo the entire creation.
fn join_new(vm: &Vm, nets: &[String]) -> Result<Option<Change>> {
    if nets.is_empty() {
        return Ok(None);
    }
    join(vm, nets).map_err(|e| match atomic_dir::remove(&vm.dir()) {
        Ok(()) => e,
        Err(removing) => err(format!(
            "{e}; could not remove VM {}: {removing}",
            vm.name()
        )),
    })
}

/// Returns None if the VM was already on exactly these networks.
fn join(vm: &Vm, nets: &[String]) -> Result<Option<Change>> {
    let change = network::change(vm.state(), |networks| {
        network::set(vm.state(), networks, vm.name(), nets)
    })?;
    Ok((change.after.members != change.before.members).then_some(change))
}

/// Load after locking: the VM may be deleted or replaced while we wait.
fn locked_vm(state: &Path, name: &str) -> Result<(Vm, lock::LifecycleGuard)> {
    let guard = lock::lifecycle(state, name)?;
    Ok((Vm::load(state, name)?, guard))
}

pub fn start(config_dir: &Path, state: &Path, name: &str, rescue: bool) -> Result<()> {
    let (vm, guard) = locked_vm(state, name)?;
    // Report a broken configuration here rather than in the worker log.
    vm.config()?;
    let init = guest_script::init(config_dir)?;
    if rescue {
        lifecycle::start(&vm, true, config_dir, &guard)?;
    } else if let Some(provision) = lifecycle::start_and_claim(&vm, config_dir, &init, guard)? {
        provision.run()?;
    }
    print_started(&vm);
    Ok(())
}

pub fn stop(state: &Path, name: &str, force: bool) -> Result<()> {
    let (vm, guard) = locked_vm(state, name)?;
    lifecycle::stop(&vm, force, &guard)
}

/// Stops every running VM, a few at a time, and prints each name.
/// A VM that fails to stop does not keep the others running.
pub fn stop_all(state: &Path, force: bool) -> Result<()> {
    let results = parallel::map(&vm::names(state)?, parallel_stops(), |name| {
        stop_if_running(state, name, force).map_err(|e| format!("{name} ({e})"))
    });
    failed(
        "could not stop",
        results.into_iter().filter_map(|r| r.err()),
    )
}

/// How many VMs stop together. Each guest's shutdown and its worker's exit take host
/// CPU: with 4 CPUs, stopping 4 together was slower than one at a time.
fn parallel_stops() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1))
}

fn stop_if_running(state: &Path, name: &str, force: bool) -> Result<()> {
    let guard = lock::lifecycle(state, name)?;
    // Deleted meanwhile.
    let Ok(vm) = Vm::load(state, name) else {
        return Ok(());
    };
    if vm.running()? {
        lifecycle::stop(&vm, force, &guard)?;
        println!("{name}");
    }
    Ok(())
}

/// An error that lists `failures` by VM after `message`, if there are any.
fn failed(message: &str, failures: impl IntoIterator<Item = String>) -> Result<()> {
    let failures: Vec<String> = failures.into_iter().collect();
    if failures.is_empty() {
        return Ok(());
    }
    Err(err(format!("{message}: {}", failures.join(", "))))
}

pub fn update(state: &Path, name: &str, options: &VmFlags) -> Result<()> {
    let (vm, guard) = locked_vm(state, name)?;
    if vm.running()? {
        return Err(err("stop the VM before updating it"));
    }
    let current = vm.config()?;
    let mut config = current.clone();
    // Before anything is saved, so invalid settings or networks change nothing.
    options.apply(&mut config)?;
    if let Some(nets) = options.networks() {
        // On a copy, which also finds networks without a free address.
        network::set(state, &mut network::load(state)?, name, nets)?;
    }
    let changed = (config != current).then_some(&config);
    let change = apply_update(&vm, options, changed, &guard)?;
    display::print_settings(&vm, &config);
    drop(guard);
    match change {
        Some(change) => change.sync(state),
        None if options.networks().is_some() => network::sync::retry(state, name),
        None => Ok(()),
    }
}

/// Apply disks, settings and networks in that order. If a later step fails,
/// report the disk resizes already committed.
fn apply_update(
    vm: &Vm,
    options: &VmFlags,
    changed: Option<&Config>,
    guard: &lock::LifecycleGuard,
) -> Result<Option<Change>> {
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
    if let Some(config) = changed {
        vm.save(config)
            .map_err(|e| with_applied(format!("save VM config: {e}"), &resized))?;
    }
    match options.networks() {
        Some(nets) => {
            join(vm, nets).map_err(|e| with_applied(format!("change networks: {e}"), &resized))
        }
        None => Ok(None),
    }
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

pub fn network(state: &Path, command: NetworkCommand) -> Result<()> {
    match command {
        NetworkCommand::Create { name, subnet } => {
            let nat = NatSubnet::from_env()?.subnet();
            let change = network::change(state, |networks| {
                networks.create(&name, subnet, nat)?;
                Ok(())
            })?;
            println!("{name}: {}", change.after.subnet(&name)?);
        }
        NetworkCommand::List => display::networks(state)?,
        NetworkCommand::Inspect(name) => display::inspect(state, &name)?,
        NetworkCommand::Delete(name) => {
            network::change(state, |networks| networks.delete(&name))?;
        }
    }
    Ok(())
}

pub fn image(state: &Path, command: ImageCommand) -> Result<()> {
    match command {
        ImageCommand::Create { vm, image } => {
            let guard = lock::lifecycle(state, &vm)?;
            let shared = lock::state(state)?;
            image::save(&Vm::load(state, &vm)?, &image, &guard, &shared)
        }
        ImageCommand::List => {
            let _shared = lock::state(state)?;
            for name in image::names(state)? {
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

pub fn export(state: &Path, name: &str) -> Result<()> {
    let (vm, guard) = locked_vm(state, name)?;
    transfer::export(&vm, Stdio::inherit(), &guard)
}

pub fn import(config_dir: &Path, state: &Path, name: &str) -> Result<()> {
    let guard = lock::lifecycle(state, name)?;
    let new_vm = NewVm::new(state, name, &guard)?;
    let shared = lock::state(state)?;
    transfer::import(new_vm, Stdio::inherit(), config_dir, &shared)
}

pub fn delete(state: &Path, name: &str, force: bool) -> Result<()> {
    let (vm, guard) = locked_vm(state, name)?;
    release(&vm, force, &guard)?;
    let mut change = None;
    let deleted = remove(&vm, &mut change);
    drop(guard);
    finish_delete(state, deleted, change)
}

/// Deletes every VM and prints each name. Without `force`, deletes nothing if any VM is
/// running. A VM that fails to stop or to be deleted does not keep the others.
pub fn delete_all(state: &Path, force: bool) -> Result<()> {
    // Hold every lock, so that no VM starts after the check.
    let vms = lock_all(state)?;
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
    // Only stopping waits; the removals stay in order, so their changes add up.
    let released = parallel::map(&vms, parallel_stops(), |(vm, guard)| {
        release(vm, force, guard).map_err(|e| e.to_string())
    });
    let mut change = None;
    let mut failures = vec![];
    for ((vm, _), released) in vms.iter().zip(released) {
        match released.and_then(|()| remove(vm, &mut change).map_err(|e| e.to_string())) {
            Ok(()) => println!("{}", vm.name()),
            Err(e) => failures.push(format!("{} ({e})", vm.name())),
        }
    }
    drop(vms);
    finish_delete(state, failed("could not delete", failures), change)
}

/// Sync committed departures only after releasing all lifecycle locks.
fn finish_delete(state: &Path, deleted: Result<()>, change: Option<Change>) -> Result<()> {
    lifecycle::sweep_stale_binaries(state);
    let synced = change.map_or(Ok(()), |change| change.sync(state));
    match (deleted, synced) {
        (Err(deleted), Err(synced)) => Err(err(format!("{deleted}; {synced}"))),
        (deleted, synced) => deleted.and(synced),
    }
}

/// Stops VM `vm` if `force` allows it, and waits until nothing holds its ports.
fn release(vm: &Vm, force: bool, guard: &lock::LifecycleGuard) -> Result<()> {
    if !vm.running()? {
        return vmm::wait_for_nat(&vm.dir());
    }
    if !force {
        return Err(err("VM is running; stop it first or use delete -f"));
    }
    // The disks go away too, so there is nothing for the guest to save.
    lifecycle::kill(vm, guard)
}

/// A departure stays committed even if removing the directory fails.
fn remove(vm: &Vm, pending: &mut Option<Change>) -> Result<()> {
    // Only this VM's lifecycle lock guards its networks, so other VMs' changes need not
    // be waited for unless it has some.
    if network::load(vm.state())?.of(vm.name()).next().is_some()
        && let Some(change) = join(vm, &[])?
    {
        change.append_to(pending);
    }
    atomic_dir::remove(&vm.dir())
}

/// Locks all VMs, skipping VMs deleted meanwhile. The name order
/// prevents deadlocks between callers that hold several locks.
fn lock_all(state: &Path) -> Result<Vec<(Vm, lock::LifecycleGuard)>> {
    let mut vms = Vec::new();
    for name in vm::names(state)? {
        let guard = lock::lifecycle(state, &name)?;
        if let Ok(vm) = Vm::load(state, &name) {
            vms.push((vm, guard));
        }
    }
    Ok(vms)
}

fn print_started(vm: &Vm) {
    println!("{}: running (ssh {})", vm.name(), vm.ssh_alias());
}

#[cfg(test)]
/// A state directory with the stopped VMs a and b.
fn two_vms(name: &str) -> std::path::PathBuf {
    use std::fs;
    let state = crate::scratch(name);
    fs::create_dir(state.join(lock::DIR)).unwrap();
    for vm in ["a", "b"] {
        fs::create_dir(state.join(vm)).unwrap();
        fs::write(state.join(vm).join("config"), "").unwrap();
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn stop_all_reports_every_vm_that_fails() {
        let state = two_vms("stop-all");
        // a's state cannot be read, and neither can b's lock.
        std::os::unix::fs::symlink("lease", state.join("a/lease")).unwrap();
        fs::create_dir(state.join(lock::DIR).join("b")).unwrap();
        let a = Vm::load(&state, "a").unwrap().running().unwrap_err();
        let b = lock::lifecycle(&state, "b").err().unwrap();
        let error = stop_all(&state, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("could not stop: a ({a}), b ({b})")
        );
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn list_shows_every_vm_even_if_one_state_cannot_be_read() {
        let state = two_vms("list");
        std::os::unix::fs::symlink("lease", state.join("a/lease")).unwrap();
        list(&state).unwrap();
        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn failed_directory_removal_still_syncs_the_departure() {
        let state = two_vms("delete-sync");
        network::change(&state, |nets| {
            nets.create("lan", None, NatSubnet::DEFAULT.subnet())?;
            for name in ["a", "b"] {
                nets.set(name, &["lan".into()], &Default::default())?;
            }
            Ok(())
        })
        .unwrap();
        // Fail removal after leaving the network, and make the sync to b observable.
        fs::write(state.join(format!(".trash-{}", std::process::id())), "").unwrap();
        std::os::unix::fs::symlink("lease", state.join("b/lease")).unwrap();
        let error = delete(&state, "a", false).unwrap_err().to_string();
        assert!(state.join("a").exists());
        assert!(network::load(&state).unwrap().of("a").next().is_none());
        assert!(
            error.contains("; the networks were saved, but /etc/hosts was not updated in: b ("),
            "{error}"
        );
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn delete_all_force_deletes_the_vms_that_it_can() {
        let state = two_vms("delete-all-force");
        std::os::unix::fs::symlink("lease", state.join("a/lease")).unwrap();
        let a = Vm::load(&state, "a").unwrap().running().unwrap_err();
        let error = delete_all(&state, true).unwrap_err();
        assert_eq!(error.to_string(), format!("could not delete: a ({a})"));
        assert!(state.join("a").exists() && !state.join("b").exists());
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
