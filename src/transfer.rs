//! Exports a stopped VM to stdout and imports it from stdin as tar.gz.
use crate::{
    Result, base,
    config::Config,
    disk::{Disk, successful},
    err,
    lock::{LifecycleGuard, StateGuard},
    ssh,
    vm::{self, NewVm, Vm},
};
use std::fs;
use std::os::fd::AsFd;
use std::path::Path;
use std::process::{Command, Stdio};

/// Not the PATH's on macOS, where GNU tar rejects the options below.
const TAR: &str = if cfg!(target_os = "macos") {
    "/usr/bin/tar"
} else {
    "tar"
};
/// Holes stay out of the stream; bsdtar finds them by default. Without the `--no` options,
/// GNU tar extracts macOS metadata as `._` files and warns about it.
const CREATE: &[&str] = if cfg!(target_os = "macos") {
    &["--no-mac-metadata", "--no-xattrs"]
} else {
    &["--sparse"]
};

/// Writes the VM to `out`, without what belongs to its host or name. The configuration goes
/// last, in an archive of its own: tar finishes an archive even if it cannot read a file,
/// and `import` rejects one without a configuration.
pub fn export(vm: &Vm, out: Stdio, _guard: &LifecycleGuard) -> Result<()> {
    if vm.running()? {
        return Err(err("stop the VM before exporting it"));
    }
    let mut files = vec![
        vm::GUEST_CONFIG.into(),
        vm::CLIENT_KEY.into(),
        base::root(Path::new("")),
        base::disk(Path::new("")),
    ];
    files.extend(Disk::ALL.map(|disk| disk.path(Path::new(""))));
    if vm.provisioned().exists() {
        files.push(vm::PROVISIONED.into());
    }
    // Level 1 takes a third of the default level's time for about 10% more output.
    let mut gzip = Command::new("gzip")
        .arg("-1")
        .stdin(Stdio::piped())
        .stdout(out)
        .spawn()?;
    let input = gzip.stdin.take().expect("piped stdin");
    // Closes `input` when done, so gzip exits even if tar fails.
    let archived = [files, vec![vm::CONFIG.into()]]
        .into_iter()
        .try_for_each(move |files| {
            let mut tar = Command::new(TAR);
            tar.arg("-c").args(CREATE).args(["-f", "-", "-C"]);
            tar.arg(vm.dir()).args(files);
            tar.stdout(input.as_fd().try_clone_to_owned()?);
            successful("tar", tar.status()?)
        });
    let compressed = gzip.wait()?;
    archived?;
    successful("gzip", compressed)
}

/// Creates the VM that `export` wrote to `input`.
pub fn import(new_vm: NewVm, input: Stdio, config_dir: &Path, shared: &StateGuard) -> Result<()> {
    new_vm.publish(shared, |vm, dir| {
        let mut tar = Command::new(TAR);
        // Reads both archives.
        tar.args(["--ignore-zeros", "-xzf", "-", "-C"])
            .arg(dir)
            .stdin(input);
        successful("tar", tar.status()?)?;
        #[cfg(target_os = "macos")]
        for image in [
            base::disk(dir),
            Disk::Overlay.path(dir),
            Disk::Storage.path(dir),
        ] {
            // Only saves space.
            let _ = crate::disk::punch_zeros(&image);
        }
        let config = fs::read_to_string(dir.join(vm::CONFIG))
            .map_err(|e| err(format!("read the exported configuration: {e}")))?;
        Config::parse(&config)?;
        let arch = std::env::consts::ARCH;
        // The boot root's libc names the architecture.
        if !base::root(dir)
            .join(format!("lib/ld-musl-{arch}.so.1"))
            .exists()
        {
            return Err(err(format!("the exported VM is not for {arch}")));
        }
        vm.write_known_hosts(dir)?;
        // SSH clients can start the VM before its first `omvm start`.
        ssh::write_config(vm, dir, config_dir)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock;
    use std::fs::File;

    #[test]
    fn publishes_only_complete_vms_of_this_architecture() {
        let vm = vm::scratch("transfer");
        let (state, dir) = (vm.state(), vm.dir());
        fs::create_dir(state.join(lock::DIR)).unwrap();
        vm.save(&Config::default()).unwrap();
        fs::create_dir(vm.guest_config()).unwrap();
        fs::write(vm.guest_config().join("ssh_host_ed25519_key.pub"), "key\n").unwrap();
        for file in ["id_ed25519", "base.img", "overlay.img", "ssh_config"] {
            fs::write(dir.join(file), file).unwrap();
        }
        File::create(dir.join("storage.img"))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let lib = base::root(&dir).join("lib");
        fs::create_dir_all(&lib).unwrap();
        let libc = lib.join(format!("ld-musl-{}.so.1", std::env::consts::ARCH));
        fs::write(&libc, "").unwrap();

        let archive = state.join("archive");
        let guard = lock::lifecycle(state, "vm").unwrap();
        let shared = lock::state(state).unwrap();
        let import = |name: &str, config_dir: &str| {
            let target = lock::lifecycle(state, name)?;
            let new_vm = NewVm::new(state, name, &target)?;
            super::import(
                new_vm,
                File::open(&archive)?.into(),
                Path::new(config_dir),
                &shared,
            )
        };
        let export = || super::export(&vm, File::create(&archive).unwrap().into(), &guard);
        export().unwrap();
        import("copy", "/config").unwrap();
        let copy = Vm::load(state, "copy").unwrap();
        assert!(fs::metadata(&archive).unwrap().len() < 1 << 20);
        let read = |file: &str| fs::read_to_string(copy.dir().join(file)).unwrap();
        assert_eq!(read("overlay.img"), "overlay.img");
        assert_eq!(read("known_hosts"), "copy.omvm key\n");
        assert!(read("ssh_config").starts_with("Host copy.omvm\n"));
        assert!(!copy.provisioned().exists());
        assert_eq!(
            fs::metadata(copy.dir().join("storage.img")).unwrap().len(),
            1 << 30
        );

        // Unsupported in ssh_config.
        import("other", "/%").unwrap_err();
        assert!(!state.join("other").exists());

        let storage = dir.join("storage.img");
        fs::rename(&storage, dir.join("moved")).unwrap();
        export().unwrap_err();
        let e = import("other", "/config").unwrap_err();
        assert!(e.to_string().contains("configuration"), "{e}");
        assert!(!state.join("other").exists());
        fs::rename(dir.join("moved"), &storage).unwrap();

        fs::rename(&libc, lib.join("ld-musl-other.so.1")).unwrap();
        export().unwrap();
        let e = import("other", "/config").unwrap_err();
        assert!(e.to_string().contains("not for"), "{e}");
        assert!(!state.join("other").exists());
        fs::remove_dir_all(state).unwrap();
    }
}
