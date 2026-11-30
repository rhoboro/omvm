//! Saved VM systems (root and overlay) that new VMs can start from.
use crate::{Result, atomic_dir, base, err, name, runtime, vm};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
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
pub fn find(state: &Path, name: &str) -> Result<PathBuf> {
    compatible(existing(state, name)?, name)
}

/// The image `create` uses unless told otherwise, if it exists.
pub fn find_default(state: &Path) -> Result<Option<PathBuf>> {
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
/// The caller holds the VM's lifecycle lock.
pub fn save(state: &Path, vm: &vm::Vm, name: &str) -> Result<()> {
    let dest = path(state, name)?;
    if dest.exists() {
        return Err(err(format!("image {name} already exists")));
    }
    let running = vm.running()?;
    // The image would lack the provisioned marker and hold a half-provisioned system.
    if running && vm.provisioning()? {
        return Err(err("init.sh is running; wait for it to finish"));
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir(state))?;
    atomic_dir::publish(&dest, |staged| {
        // The lifecycle lock keeps the base unchanged; only the overlay needs a freeze.
        base::copy(&vm.dir, staged)?;
        let copy = || vm::copy_overlay(&vm.dir, staged);
        if running {
            runtime::while_frozen(vm, copy)?;
        } else {
            copy()?;
        }
        base::mark_format(staged).map_err(Into::into)
    })
}

/// Saved image names; the caller holds the state lock.
pub fn names(state: &Path) -> Result<Vec<String>> {
    name::list(&dir(state), |_| true)
}

/// Also removes images of other formats, which `find` rejects.
pub fn remove(state: &Path, name: &str) -> Result<()> {
    atomic_dir::remove(&existing(state, name)?)
}

pub fn remove_all(state: &Path) -> Result<()> {
    for name in names(state)? {
        remove(state, &name)?;
        println!("{name}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_images_can_be_removed() {
        let state = crate::scratch("image-remove");
        fs::create_dir_all(dir(&state).join("old")).unwrap();
        fs::write(dir(&state).join("old/format"), "omvm-0").unwrap();
        assert!(find(&state, "old").is_err());
        remove_all(&state).unwrap();
        assert!(names(&state).unwrap().is_empty());
        assert!(remove(&state, "old").is_err());
        fs::remove_dir_all(&state).unwrap();
    }
}
