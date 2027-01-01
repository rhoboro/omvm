# Chapter 4: The Base System, Sparse Disks, and Image Management — `src/base.rs`, `src/base_build.rs`, `src/disk.rs`, `src/image.rs`, `src/atomic_dir.rs`

English | [日本語](../ja/omvm_internals/04-base-disks-and-images.md)

Chapter 3 showed how the guest mounts `base.img`, `overlay.img`, `storage.img`, and the boot root (`root/`). This chapter shifts back to the host to examine how those directories and disk images are built, cloned, resized, and snapshotted.

Two themes run through these modules: crash-safe atomicity—ensuring that an interrupted command or power loss never leaves a half-built base, VM, or image visible—and exploiting host filesystem primitives to clone multi-gigabyte disks in milliseconds.

## 4.1 Background: Sparse Files, Copy-on-Write Clones, Hard Links, and `fsfreeze`

### 1. Sparse Files

When a VM is created with a 20 GiB `overlay.img` and a 10 GiB `storage.img`, writing 30 GiB of zeroes to the host disk would waste both time and storage.

Modern Unix filesystems (APFS, ext4, XFS, Btrfs) support sparse files. Creating a file and extending its logical size with `ftruncate(2)` (`File::set_len` in Rust) records a 20 GiB file length in the inode without allocating any physical data blocks. Unallocated regions ("holes") read back as zeroes automatically, and physical blocks are allocated on demand only as the guest writes to them.

`Disk::usage` in `src/disk.rs` retrieves both the logical capacity and the actual host allocation from a single `stat(2)` (`fs::metadata`) call:

```rust
// src/disk.rs
pub fn usage(self, dir: &Path) -> io::Result<(Option<u32>, u64)> {
    let meta = fs::metadata(self.path(dir))?;
    Ok((capacity_gib(meta.len()), meta.blocks() * 512))
}
```

`meta.len()` (`st_size`) returns the apparent capacity (e.g., 20 GiB), while `meta.blocks()` (`st_blocks`) returns the number of 512-byte blocks actually allocated on disk. `omvm list` displays these two values in its `DISK/OVERLAY(GiB)` and `USED(GiB)` columns.

### 2. Copy-on-Write (CoW) Clones (`clonefile` and `reflink`)

Even with sparse files, once a guest installs packages and compiles code into `overlay.img`, copying several gigabytes of allocated blocks byte by byte during `omvm image create` or `omvm create --image` would take seconds and double disk usage.

Copy-on-write filesystems (APFS on macOS; Btrfs and XFS on Linux) can create a lightweight clone of a file—or an entire directory tree—that shares the existing data extents with the source. New blocks are allocated only when either the source or the clone overwrites an extent:

- macOS (APFS): The `clonefile(2)` system call clones an entire file or directory tree (`<VM>/root/`) in a single kernel call.
- Linux: `cp -a --reflink=auto --sparse=always` uses the `FICLONE` ioctl when supported by the underlying filesystem, and falls back to a sparse-aware copy on filesystems like ext4.

### 3. Hard Links and Page Cache Sharing

How does a hard link (`link(2)` / `fs::hard_link`) differ from a CoW clone, and why does `omvm` use both?

- A CoW clone creates a distinct inode with its own metadata that initially points to the same physical blocks. Modifying one file does not affect the other. However, because the inodes are distinct, the host kernel may maintain separate page cache entries for each clone.
- A hard link creates a second directory entry pointing to the exact same inode. Because `base.img` is attached read-only (`Access::ReadOnly`) and never modified after creation, `base::copy` hard-links `base.img` into every VM and image directory. Every running VM on the host therefore shares a single host kernel page cache for the Ubuntu base system.

### 4. Freezing a Live Filesystem (`fsfreeze`)

Cloning a stopped VM's `overlay.img` produces a clean filesystem because the guest has already unmounted it. Cloning `overlay.img` while the guest is running, however, would capture the disk while the guest kernel holds dirty pages in RAM and uncommitted transactions in the ext4 journal.

Linux provides the `FIFREEZE` and `FITHAW` ioctls (invoked by `fsfreeze -f` and `fsfreeze -u`) to snapshot a mounted filesystem safely:

1. `fsfreeze -f` blocks new write system calls on the filesystem.
2. It flushes all dirty pages in the guest page cache out to the `virtio-blk` device (`overlay.img`).
3. It commits the ext4 journal and marks the filesystem clean on disk.

Once frozen, the host can clone `overlay.img` in a few milliseconds and immediately tell the guest to thaw (`fsfreeze -u`), capturing a crash-consistent, journal-clean image without stopping the VM.

## 4.2 Atomic File and Directory Operations (`src/file.rs`, `src/atomic_dir.rs`)

POSIX guarantees that `rename(2)` within the same filesystem is atomic: readers see either the old entry or the new entry, never a half-written file or directory. `src/file.rs` and `src/atomic_dir.rs` build on this guarantee.

### Atomic File Updates (`src/file.rs`)

```rust
// src/file.rs
pub fn replace(path: &Path, contents: &str) -> io::Result<()> {
    write_and_rename(path, contents, false)
}

pub fn save(path: &Path, contents: &str) -> io::Result<()> {
    write_and_rename(path, contents, true)
}

fn write_and_rename(path: &Path, contents: &str, sync: bool) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    // Left by an interrupted replacement, perhaps with another mode.
    remove_if_exists(Path::new(&tmp))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(contents.as_bytes())?;
        // fsync(2) rather than sync_all, which on macOS also flushes the drive's cache
        // (F_FULLFSYNC) and slowed `create` by about 10 ms.
        // SAFETY: fsync takes a descriptor that `file` keeps open.
        if sync && unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        fs::rename(&tmp, path)
    })();
    result.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}
```

Both `replace` and `save` write to `<path>.new` with mode `0600` and rename it over `<path>`:

- `save` (used for `config` and `networks.conf`) calls `fsync(2)` before `rename` so that a host OS crash cannot leave a zero-length file behind due to delayed allocation. Note that it calls `libc::fsync` directly rather than Rust's `File::sync_all()`: on macOS, `sync_all()` issues `fcntl(F_FULLFSYNC)`, which flushes the NVMe controller's hardware cache and adds ~10 ms to every `create`.
- `replace` (used for `ssh_config` and `hosts-generation`) omits the `fsync` because those files are regenerated on every boot anyway.

### Publishing, Replacing, and Removing Directories (`src/atomic_dir.rs`)

VM directories (`<VM>/`), image directories (`.images/<name>/`), and the base directory (`.base/`) contain multiple files and must appear and disappear as a unit:

```rust
// src/atomic_dir.rs
const STAGING_PREFIX: &str = ".staging-";
const TRASH_PREFIX: &str = ".trash-";

/// Fills a private directory and renames it to `dest`, which is therefore never partial.
pub fn publish(
    dest: &Path,
    _shared: &StateGuard,
    fill: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    stage(dest, fill, |staged| fs::rename(staged, dest))
}

fn stage(
    dest: &Path,
    fill: impl FnOnce(&Path) -> Result<()>,
    commit: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<()> {
    sweep(dest.parent().expect("published directories have a parent"));
    let staged = dest.with_file_name(format!("{STAGING_PREFIX}{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&staged)?;
    let result = fill(&staged).and_then(|()| commit(&staged).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    result
}

/// Deletes `dir` after renaming it away, so an interruption never leaves it partial.
pub fn remove(dir: &Path) -> Result<()> {
    // Named after `dir`, so that trash that cannot be deleted does not keep the others.
    let name = dir.file_name().expect("removed directories have a name");
    let trash = dir.with_file_name(format!(
        "{TRASH_PREFIX}{}-{}",
        name.display(),
        std::process::id()
    ));
    remove_if_exists(&trash)?;
    fs::rename(dir, &trash)?;
    remove_if_exists(&trash).map_err(Into::into)
}
```

1. `publish`: Sweeps any leftover `.staging-*` or `.trash-*` directories, creates `.staging-<PID>`, runs the `fill` closure inside it, and renames it to `dest` only on success.
2. `remove`: Renames `dir` to `.trash-<NAME>-<PID>` first and then deletes the contents recursively. Even if `rm` is interrupted halfway through, the VM or image name has already vanished atomically, and the next `sweep` cleans up the trash directory.
3. `replace` and `restore` (used when rebuilding `.base/`): Because `rename(2)` cannot overwrite a non-empty directory, `replace_by_rename` first renames the existing `.base` to `.previous-.base`, then renames `.staging-<PID>` to `.base`, and finally deletes `.previous-.base`. If the process is killed between the two renames, the next call to `restore` sees that `.base` is missing while `.previous-.base` exists, and automatically renames `.previous-.base` back into place.

## 4.3 Building the Ubuntu Base (`src/base_build.rs`, `guest/omvm-build`)

How can an unprivileged process on macOS or Linux unpack an Ubuntu rootfs into an ext4 image with `root:root` ownership and run `apt-get install openssh-server socat`? macOS cannot mount ext4 at all, and an unprivileged Linux user cannot `mount` or `chown` files to `root`.

`omvm` solves this by booting a throwaway VM (`omvm __build`) whose guest kernel mounts the blank `base.img` as `root` and provisions it from the inside:

```mermaid
sequenceDiagram
    participant Host as Host (omvm init / base_build::build_in)
    participant Builder as Throwaway VM (omvm __build)
    participant Script as Guest (/omvm-build)

    Host->>Host: Download and verify SHA-256 of Alpine minirootfs and Ubuntu Base tarballs
    Host->>Host: Unpack Alpine into <staged>/root/, format 512 MiB sparse ext4 (base.img)
    Host->>Builder: Spawn omvm __build <staged> (2 vCPUs, 1024 MiB RAM, NAT enabled)
    Builder->>Script: Run guest/omvm-build as /omvm-init
    Script->>Script: Mount base.img at /mnt and unpack ubuntu.tar.gz
    Script->>Script: chroot /mnt: apt update, upgrade, install openssh-server socat iproute2 sudo
    Script->>Script: Create ubuntu user, write apt/dpkg tuning, umount & sync
    Script-->>Host: Print package versions and "done" on stdout, then exit
    Host->>Host: Prune <staged>/root/ down to BusyBox, musl, and used applets (prune_boot_root)
    Host->>Host: Atomically replace .base/ via atomic_dir::replace
```

Let us look at `build_in` in `src/base_build.rs`:

```rust
// src/base_build.rs
fn build_in(dir: &Path) -> Result<()> {
    let root = base::root(dir);
    fs::create_dir(&root)?;
    let inputs = root.join("build");
    fs::create_dir(&inputs)?;
    let tarball = inputs.join("alpine.tar.gz");
    eprintln!("base: downloading the Alpine {ALPINE_VERSION} boot root");
    download(&tarball, &alpine_url(), ALPINE.sha256)?;
    check_command(
        Command::new("tar")
            .arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(&root),
    )?;
    // guest/omvm-build unpacks this onto the base disk.
    eprintln!("base: downloading Ubuntu Base {UBUNTU_VERSION}");
    download(&inputs.join("ubuntu.tar.gz"), &ubuntu_url(), UBUNTU.sha256)?;
    disk::format(&base::disk(dir), DISK_BYTES, base::LABEL)?;
    let (stdout, log) = run_builder(dir)?;
    vmm::remove_nat_files(dir)?;
    let stdout = String::from_utf8_lossy(&stdout);
    let Some(text) = stdout.trim_end().strip_suffix(base::DONE) else {
        for line in stdout.lines().chain(String::from_utf8_lossy(&log).lines()) {
            eprintln!("{}", printable(line));
        }
        return Err(err("building the Ubuntu base failed"));
    };
    fs::write(versions(dir), printable(text.trim()))?;
    base::mark_format(dir)?;
    fs::remove_dir_all(inputs)?;
    prune_boot_root(&root).map_err(Into::into)
}
```

Two details stand out:

1. Verifying completion via `DONE` on stdout: `libkrun` exits with status `0` even if the guest `init` crashes and triggers a kernel panic. Checking only `child.wait()` would publish an empty or half-installed `base.img`. Instead, `guest/omvm-build` prints `done` (`DONE`) as its final line on stdout after unmounting `/mnt` and calling `sync`, and `build_in` rejects the build unless stdout ends with that token.
2. Pruning the boot root (`prune_boot_root`): A stock Alpine minirootfs contains ~400 files and directories. Because `root/` is cloned into every VM and image and deleted on `omvm delete`, every entry costs time on deletion. `prune_boot_root` strips `root/` down to `musl`, `busybox`, the applet symlinks in `BOOT_APPLETS` that `omvm-init` actually calls, and the top-level mountpoint directories (~30 entries total). Together with the other measures of that release, `delete -f` went from 38 ms to 14 ms.

Inside `guest/omvm-build`, the script also configures `apt` and `dpkg` inside the Ubuntu image to minimize disk usage and I/O in every future VM:

```sh
# guest/omvm-build (excerpt)
cat > /mnt/etc/apt/apt.conf.d/90omvm <<'APT'
Acquire::Retries "2";
Acquire::http::Timeout "30";
Acquire::https::Timeout "30";
// Keep package lists compressed and skip translations: they live in each VM's overlay.
Acquire::GzipIndexes "true";
Acquire::Languages "none";
// Build the package cache in memory instead of writing about 100 MB per apt-get update.
Dir::Cache::pkgcache "";
Dir::Cache::srcpkgcache "";
// apt-get otherwise keeps every downloaded .deb in /var/cache/apt/archives.
APT::Keep-Downloaded-Packages "false";
// dpkg uses force-unsafe-io, so this flush keeps packages intact if the VM dies right after.
DPkg::Post-Invoke { "sync"; };
APT
# dpkg otherwise syncs every unpacked file, which costs a host fsync per file.
echo force-unsafe-io > /mnt/etc/dpkg/dpkg.cfg.d/90omvm
```

Keeping package lists compressed and building the binary cache in memory saves ~100 MB of writes to `overlay.img` on every `apt-get update`. Setting `force-unsafe-io` stops `dpkg` from issuing an `fsync` after every single unpacked file, replacing hundreds of host flushes with a single `sync` at the end of the `dpkg` run (`DPkg::Post-Invoke`).

## 4.4 Sparse Disk Creation, Templates, and Resizing (`src/disk.rs`)

### Formatting with `lazy_journal_init=1` and Caching `.templates/`

```rust
// src/disk.rs
pub fn format(path: &Path, bytes: u64, label: &str) -> Result<()> {
    File::create(path)?.set_len(bytes)?;
    check_command(
        e2fs_command("mke2fs")
            .args(["-q", "-F", "-t", "ext4", "-m", "0", "-L", label])
            // A new sparse file reads as zeros, so zeroing the journal would only allocate it.
            .args(["-E", "lazy_journal_init=1"])
            .arg(path),
    )
}
```

- `-m 0` disables the 5% root-reserved block pool, making the full disk capacity available to the `ubuntu` user.
- `-E lazy_journal_init=1` prevents `mke2fs` from writing zeroes across the ext4 journal blocks. Because a newly created sparse file already reads as zeroes, explicitly zeroing the journal would only force the host filesystem to allocate physical blocks for it.

To avoid spawning `mke2fs` on every `omvm create`, `Disk::create_from_template` caches formatted empty images of the default sizes (`overlay-20g-<VERSION>.img` and `storage-10g-<VERSION>.img`) in `$OMVM_HOME/.templates/` and clones them with `disk::clone`.

### Crash-Safe Disk Resizing (`Disk::resize`)

When a user resizes a stopped VM's disk with `omvm update NAME --overlay 40`, running `e2fsck` and `resize2fs` directly on `overlay.img` would risk corrupting the VM's disk if the process were interrupted mid-operation. Instead, `Disk::resize` works on a clone and commits with `rename`:

```rust
// src/disk.rs
    pub fn resize(self, vm: &LifecycleGuard, size_gib: u32) -> Result<bool> {
        let dir = vm.dir();
        if !self.needs_resize(dir, size_gib)? {
            return Ok(false);
        }
        let path = self.path(dir);
        let staged = dir.join(format!("{}.resize", self.name()));
        file::remove_if_exists(&staged)?;
        stage_image(&path, &staged, |copy| {
            clone(&path, copy)?;
            resize_in_place(copy, size_gib)
        })?;
        Ok(true)
    }

fn stage_image(dest: &Path, tmp: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let result = build(tmp).and_then(|()| fs::rename(tmp, dest).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn resize_in_place(path: &Path, size_gib: u32) -> Result<()> {
    let check = status(e2fs_command("e2fsck").args(["-f", "-p"]).arg(path))?;
    if !matches!(check.code(), Some(0 | 1)) {
        return Err(err(format!(
            "e2fsck exited with {check}; disk was not resized"
        )));
    }
    check_command(
        e2fs_command("resize2fs")
            .arg(path)
            .arg(format!("{size_gib}G")),
    )?;
    let image = OpenOptions::new().write(true).open(path)?;
    image.set_len(u64::from(size_gib) * GIB)?;
    image.sync_all().map_err(Into::into)
}
```

When `omvm create --image IMG --overlay 40` resizes an overlay inside an unpublished staging directory, it calls `resize_unpublished` (which calls `resize_in_place` directly) because a failure discards the entire staging directory anyway, saving one extra clone.

## 4.5 Freezing a Running VM to Save an Image (`src/image.rs`, `lifecycle::while_frozen`)

Finally, let us look at how `image::save` snapshots a VM:

```rust
// src/image.rs
pub fn save(vm: &vm::LockedVm, name: &str, shared: &StateGuard) -> Result<()> {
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
        let copy_base = || base::copy(vm.dir(), staged);
        let copy_overlay = || vm::copy_overlay(vm.dir(), staged);
        if running {
            lifecycle::while_frozen(vm, copy_base, copy_overlay)?;
        } else {
            copy_base()?;
            copy_overlay()?;
        }
        base::mark_format(staged).map_err(Into::into)
    })
}
```

When the VM is running, `lifecycle::while_frozen` coordinates with the guest's `freeze.sock` relay:

```rust
// src/lifecycle/mod.rs
pub fn while_frozen(
    vm: &LockedVm,
    meanwhile: impl FnOnce() -> Result<()>,
    copy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let console = vm.console_log();
    let not_frozen = || {
        err(format!(
            "the guest could not freeze its disk; see {}",
            console.display()
        ))
    };
    let mut stream = UnixStream::connect(vm.freeze_socket()).map_err(|_| not_frozen())?;
    meanwhile()?;
    if !sys::receives(&stream, guest::FROZEN, FREEZE_TIMEOUT) {
        return Err(not_frozen());
    }
    let copied = copy();
    let thawed = stream.write_all(guest::THAW).is_ok()
        && sys::receives(&stream, guest::THAWED, FREEZE_TIMEOUT);
    copied?;
    if !thawed {
        return Err(err(format!(
            "the guest did not confirm that its disk was thawed; see {}",
            console.display()
        )));
    }
    Ok(())
}
```

Recall the guest's relay command from Chapter 3:

```sh
# guest/omvm-init
relay "VSOCK-LISTEN:$FREEZE_PORT,fork" "SYSTEM:trap true PIPE; fsfreeze -f /mnt || exit; \
echo frozen; read -r _; fsfreeze -u /mnt && echo thawed"
```

1. As soon as the host connects to `<VM>/freeze.sock`, the guest begins flushing dirty pages with `fsfreeze -f /mnt`.
2. While the guest is busy flushing, the host runs `meanwhile()` (`base::copy`: cloning `root/` and hard-linking `base.img`). Doing this before waiting for `frozen\n` overlaps the base copy with the guest's flush and keeps the actual freeze window as short as possible (~3 ms on APFS).
3. Once `frozen\n` arrives, the host runs `copy()` (`vm::copy_overlay`), sends a newline `\n` (`guest::THAW`), and waits for `thawed\n`.
4. If the host `omvm` process is killed with `SIGKILL` while the guest is frozen, the kernel closes `stream`. On the guest side, `read -r _` immediately sees EOF and proceeds to `fsfreeze -u /mnt`, guaranteeing that the guest is never left frozen.
