//! Saved VM systems (root and overlay) that new VMs can start from.
use crate::{
    Result, atomic_dir, base, err, file, lifecycle,
    lock::{LifecycleGuard, StateGuard},
    name, vm,
};
use std::path::{Path, PathBuf};

const DEFAULT: &str = "default";

fn dir(state: &Path) -> PathBuf {
    state.join(".images")
}

fn path(state: &Path, name: &str) -> Result<PathBuf> {
    name::check("image", name)?;
    Ok(dir(state).join(name))
}

fn existing(state: &Path, name: &str) -> Result<PathBuf> {
    let path = path(state, name)?;
    if !path.is_dir() {
        return Err(err(format!("image {name} does not exist")));
    }
    Ok(path)
}

/// An existing image to create a VM from.
pub fn find(state: &Path, name: &str, _shared: &StateGuard) -> Result<PathBuf> {
    compatible(existing(state, name)?, name)
}

/// The image `create` uses unless told otherwise, if it exists.
pub fn find_default(state: &Path, _shared: &StateGuard) -> Result<Option<PathBuf>> {
    let path = path(state, DEFAULT)?;
    if !path.is_dir() {
        return Ok(None);
    }
    let path = compatible(path, DEFAULT)?;
    eprintln!("Using image {DEFAULT} (--no-image to start from the Ubuntu base)");
    Ok(Some(path))
}

fn compatible(path: PathBuf, name: &str) -> Result<PathBuf> {
    base::check_format(
        &path,
        &format!("image {name}"),
        &format!("delete it with omvm image delete {name}"),
    )?;
    Ok(path)
}

/// Copy a VM's system, freezing its overlay disk if it is running.
pub fn save(vm: &vm::Vm, name: &str, guard: &LifecycleGuard, shared: &StateGuard) -> Result<()> {
    let state = vm.state();
    let dest = path(state, name)?;
    if dest.exists() {
        return Err(err(format!("image {name} already exists")));
    }
    // The image records the current format, so its VM must have it too.
    vm.config()?;
    let running = vm.running()?;
    // The image would lack the provisioned marker and hold a half-provisioned system.
    if running && vm.provisioning()? {
        return Err(err("init.sh is running; wait for it to finish"));
    }
    file::create_private_dir(&dir(state))?;
    atomic_dir::publish(&dest, shared, |staged| {
        // The lifecycle lock keeps the base unchanged; only the overlay needs a freeze.
        let copy_base = || base::copy(&vm.dir(), staged);
        let copy_overlay = || vm::copy_overlay(&vm.dir(), staged);
        if running {
            lifecycle::while_frozen(vm, guard, copy_base, copy_overlay)?;
        } else {
            copy_base()?;
            copy_overlay()?;
        }
        base::mark_format(staged).map_err(Into::into)
    })
}

/// Saved image names. Without the state lock, an operation in progress may change them.
pub fn names(state: &Path) -> Result<Vec<String>> {
    name::list(&dir(state), |_| true)
}

/// Also removes images of other formats, which `find` rejects.
pub fn remove(state: &Path, name: &str, _shared: &StateGuard) -> Result<()> {
    atomic_dir::remove(&existing(state, name)?)
}

pub fn remove_all(state: &Path, shared: &StateGuard) -> Result<()> {
    for name in names(state)? {
        remove(state, &name, shared)?;
        println!("{name}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock;
    use std::fs;

    #[test]
    fn vms_in_other_formats_are_not_saved() {
        let vm = vm::scratch("image-format");
        let state = vm.state();
        fs::create_dir(state.join(lock::DIR)).unwrap();
        fs::write(vm.dir().join("config"), "omvm-0\n").unwrap();
        let guard = lock::lifecycle(state, vm.name()).unwrap();
        let shared = lock::state(state).unwrap();
        let e = save(&vm, "img", &guard, &shared).err().unwrap();
        assert!(
            e.to_string().contains("unsupported VM configuration"),
            "{e}"
        );
        assert!(!dir(state).exists());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn incompatible_images_can_be_removed() {
        let state = crate::scratch("image-remove");
        fs::create_dir(state.join(lock::DIR)).unwrap();
        fs::create_dir_all(dir(&state).join("old")).unwrap();
        fs::write(dir(&state).join("old/format"), "omvm-0").unwrap();
        let shared = lock::state(&state).unwrap();
        assert!(find(&state, "old", &shared).is_err());
        remove_all(&state, &shared).unwrap();
        assert!(names(&state).unwrap().is_empty());
        assert!(remove(&state, "old", &shared).is_err());
        fs::remove_dir_all(&state).unwrap();
    }
}
