//! The worker's binary: this omvm linked into `<state>/.bin/`, so that replacing the
//! installed binary does not affect running VMs.
use crate::vm::Vm;
use crate::{Result, err, file};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

fn current_binary_key() -> Result<(PathBuf, String)> {
    use std::os::unix::fs::MetadataExt;
    let installed = std::env::current_exe()?.canonicalize()?;
    let meta = fs::metadata(&installed)?;
    let key = format!("{}-{}-{}", meta.dev(), meta.ino(), meta.mtime());
    Ok((installed, key))
}

/// Links this binary into `<state>/.bin/<id>/omvm` for the worker and its action helpers,
/// so replacing or removing the installed binary does not affect a running VM while
/// keeping the executable name `omvm`. Sharing one path across VMs keeps macOS's
/// first-exec verification cache hot instead of paying ~20 ms on every `create`. Workers
/// hold a shared flock on their binary for life, so unused older entries are swept.
/// The returned file holds that lock until the worker takes its own.
pub(super) fn link_executable(vm: &Vm) -> Result<(PathBuf, File)> {
    let (installed, key) = current_binary_key()?;
    let bin_dir = vm.state().join(".bin");
    let entry_dir = bin_dir.join(&key);
    let path = entry_dir.join("omvm");
    // Another process's sweep can remove the entry until it is locked.
    loop {
        file::create_private_dir(&entry_dir)?;
        if !is_same_file(&installed, &path)? && !path.is_file() {
            let tmp = entry_dir.join(format!(".omvm-{}", std::process::id()));
            let _ = file::remove_if_exists(&tmp);
            let installed_tmp = fs::hard_link(&installed, &tmp)
                .or_else(|_| fs::copy(&installed, &tmp).map(drop))
                .and_then(|()| fs::rename(&tmp, &path));
            if let Err(e) = installed_tmp {
                let _ = file::remove_if_exists(&tmp);
                if !entry_dir.is_dir() {
                    continue;
                }
                if !path.is_file() {
                    return Err(err(format!(
                        "install {} as {}: {e}",
                        installed.display(),
                        path.display()
                    )));
                }
            }
        }
        let Some(file) = file::if_exists(File::open(&path))? else {
            continue;
        };
        file.lock_shared()?;
        let locked = file.metadata()?;
        if fs::metadata(&path).is_ok_and(|m| file::same(&m, &locked)) {
            sweep_bin_dir(&bin_dir, Some(&key));
            return Ok((path, file));
        }
    }
}

/// Removes stale cached worker binaries in `<state>/.bin/` from older builds that no
/// running worker holds, keeping the current binary's link so macOS keeps it cached.
pub fn sweep_stale_binaries(state: &Path) {
    let keep = current_binary_key().ok().map(|(_, key)| key);
    sweep_bin_dir(&state.join(".bin"), keep.as_deref());
}

fn sweep_bin_dir(bin_dir: &Path, keep: Option<&str>) {
    let Ok(entries) = fs::read_dir(bin_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if keep == Some(name) {
            continue;
        }
        let path = entry.path();
        let binary = path.join("omvm");
        if let Ok(file) = File::open(&binary) {
            if file.try_lock().is_ok() {
                let _ = fs::remove_dir_all(&path);
            }
        } else if path.is_dir() {
            let _ = fs::remove_dir(&path);
        }
    }
}

fn is_same_file(a: &Path, b: &Path) -> Result<bool> {
    let a = fs::metadata(a)?;
    Ok(file::if_exists(fs::metadata(b))?.is_some_and(|b| file::same(&a, &b)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_bin_dir_keeps_locked_and_current_binaries_and_removes_stale_ones() {
        let dir = crate::scratch("sweep-bin");
        let current = dir.join("1-1-1");
        let running = dir.join("1-2-1");
        let stale = dir.join("1-3-1");
        for entry in [&current, &running, &stale] {
            fs::create_dir(entry).unwrap();
            fs::write(entry.join("omvm"), "bin").unwrap();
        }
        let held = File::open(running.join("omvm")).unwrap();
        held.lock_shared().unwrap();

        sweep_bin_dir(&dir, Some("1-1-1"));
        assert!(current.join("omvm").is_file());
        assert!(running.join("omvm").is_file());
        assert!(!stale.exists());

        // A child forked by a parallel test can keep the lock alive until exec
        // even if we close our descriptor.
        held.unlock().unwrap();
        sweep_bin_dir(&dir, None);
        assert!(!current.exists());
        assert!(!running.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn is_same_file_matches_only_links_to_the_file() {
        let dir = crate::scratch("same-file");
        let (file, link, copy) = (dir.join("file"), dir.join("link"), dir.join("copy"));
        fs::write(&file, "omvm").unwrap();
        fs::hard_link(&file, &link).unwrap();
        fs::copy(&file, &copy).unwrap();
        assert!(is_same_file(&file, &link).unwrap());
        assert!(!is_same_file(&file, &copy).unwrap());
        assert!(!is_same_file(&file, &dir.join("missing")).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }
}
