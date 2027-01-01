//! Creates a VM's directory: its keys, disks and settings.
use super::{
    AUTHORIZED_KEY, CLIENT_KEY, GUEST_CONFIG, HOST_KEY, LockedVm, Vm, copy_overlay, save_config,
};
use crate::{
    Result, atomic_dir, base, config::Config, disk::Disk, err, lock::StateGuard, parallel,
    sys::check_command,
};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// macOS limits a Unix socket path to 103 bytes plus the terminating NUL.
const MAX_SOCKET_PATH: usize = 103;

/// Where a new VM's root comes from.
pub enum Base {
    /// The base (see `base`) with an empty overlay.
    Fresh { dir: PathBuf, overlay_gib: u32 },
    /// A saved image (see `image`), whose overlay keeps its size without `overlay_gib`.
    Image {
        dir: PathBuf,
        overlay_gib: Option<u32>,
    },
}

/// A VM to create. The lifecycle lock must outlive publication, including during import.
pub struct NewVm(LockedVm);

impl NewVm {
    /// The new VM `name`, locked and checked before any slow preparation.
    pub fn new(state: &Path, name: &str) -> Result<Self> {
        let vm = Vm::named(state, name)?.lock()?;
        if vm.dir().try_exists()? {
            return Err(err(format!("VM {name} already exists")));
        }
        if vm
            .sockets()
            .iter()
            .any(|path| path.as_os_str().len() > MAX_SOCKET_PATH)
        {
            return Err(err(
                "VM path is too long for its sockets; use a shorter name or OMVM_HOME",
            ));
        }
        Ok(Self(vm))
    }

    pub fn create(
        self,
        config: &Config,
        storage_gib: u32,
        base: &Base,
        shared: &StateGuard,
    ) -> Result<LockedVm> {
        eprintln!("{}: preparing guest disks", self.0.name());
        self.publish(shared, |vm, dir| {
            prepare(vm, dir, config, storage_gib, base, shared)
        })
    }

    /// Makes the VM's directory from the staging directory that `fill` fills.
    pub fn publish(
        self,
        shared: &StateGuard,
        fill: impl FnOnce(&Vm, &Path) -> Result<()>,
    ) -> Result<LockedVm> {
        let vm = self.0;
        atomic_dir::publish(vm.dir(), shared, |dir| fill(&vm, dir))?;
        Ok(vm)
    }
}

/// Fills the staging directory before it becomes `vm.dir()`.
fn prepare(
    vm: &Vm,
    dir: &Path,
    config: &Config,
    storage_gib: u32,
    base: &Base,
    shared: &StateGuard,
) -> Result<()> {
    let state = vm.state();
    let cfg = dir.join(GUEST_CONFIG);
    fs::DirBuilder::new().mode(0o700).create(&cfg)?;
    let client_key = dir.join(CLIENT_KEY);
    let host_key_path = cfg.join(HOST_KEY);
    let keygen = |key: &Path| {
        check_command(
            Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(key),
        )
    };
    // Independent processes: running them together takes about a third of the time.
    let prepare = |first: Job, second: Job| {
        run_parallel(&[
            // omvm logs in with its own key so the host agent only signs for guest processes.
            &|| keygen(&client_key),
            &|| keygen(&host_key_path),
            &|| Disk::Storage.create_from_template(state, dir, storage_gib, shared),
            first,
            second,
        ])
    };
    match base {
        Base::Fresh {
            dir: base,
            overlay_gib,
        } => prepare(
            &|| Disk::Overlay.create_from_template(state, dir, *overlay_gib, shared),
            &|| base::copy(base, dir),
        ),
        Base::Image {
            dir: image,
            overlay_gib,
        } => prepare(&|| base::copy(image, dir), &|| {
            copy_overlay(image, dir)?;
            if let Some(size) = overlay_gib {
                Disk::Overlay.resize_unpublished(dir, *size)?;
            }
            Ok(())
        }),
    }?;
    fs::rename(client_key.with_extension("pub"), cfg.join(AUTHORIZED_KEY))?;
    vm.write_known_hosts(dir)?;
    save_config(dir, config)
}

type Job<'a> = &'a (dyn Fn() -> Result<()> + Sync);

/// Runs `jobs` on their own threads and returns the first error.
fn run_parallel(jobs: &[Job]) -> Result<()> {
    parallel::map(jobs, jobs.len(), |job| job())
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_vm_needs_a_valid_unused_name() {
        let vm = crate::vm::scratch("new");
        let state = vm.state();
        let e = NewVm::new(state, "vm").err().unwrap();
        assert_eq!(e.to_string(), "VM vm already exists");
        assert!(NewVm::new(state, "../vm").is_err());
        assert!(NewVm::new(state, "other").is_ok());
        fs::remove_dir_all(state).unwrap();
    }
}
