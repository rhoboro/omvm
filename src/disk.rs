use crate::lock::{LifecycleGuard, StateGuard};
use crate::{
    HOMEBREW, Result, VERSION, err, file,
    sys::{check_command, status},
};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const GIB: u64 = 1 << 30;

#[derive(Clone, Copy)]
pub enum Disk {
    Overlay,
    Storage,
}

impl Disk {
    pub const ALL: [Self; 2] = [Self::Overlay, Self::Storage];

    pub fn name(self) -> &'static str {
        match self {
            Self::Overlay => "overlay",
            Self::Storage => "storage",
        }
    }

    /// The ext4 label, limited to 16 bytes, by which the guest finds the disk.
    pub fn label(self) -> &'static str {
        match self {
            Self::Overlay => "omvm-ovl",
            Self::Storage => "omvm-data",
        }
    }

    pub fn path(self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.img", self.name()))
    }

    pub fn create(self, dir: &Path, size_gib: u32) -> Result<()> {
        format(&self.path(dir), u64::from(size_gib) * GIB, self.label())
    }

    pub fn default_gib(self) -> u32 {
        match self {
            Self::Overlay => 20,
            Self::Storage => 10,
        }
    }

    /// Clones a cached empty image for the default size, or formats a fresh one.
    pub fn create_from_template(
        self,
        state: &Path,
        dir: &Path,
        size_gib: u32,
        _shared: &StateGuard,
    ) -> Result<()> {
        if size_gib != self.default_gib() {
            return self.create(dir, size_gib);
        }
        clone(&self.template(state)?, &self.path(dir))
    }

    /// The cached empty image of the default size, formatted by this release. Formatting
    /// it removes the other releases' images and what interrupted commands left.
    fn template(self, state: &Path) -> Result<PathBuf> {
        let templates = state.join(".templates");
        let name = format!("{}-{}g-{VERSION}.img", self.name(), self.default_gib());
        let template = templates.join(&name);
        if template.is_file() {
            return Ok(template);
        }
        file::create_private_dir(&templates)?;
        let prefix = format!("{}-", self.name());
        for entry in fs::read_dir(&templates)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.trim_start_matches('.').starts_with(&prefix) {
                file::remove_if_exists(&entry.path())?;
            }
        }
        let tmp = templates.join(format!(".{name}.{}", std::process::id()));
        stage_image(&template, &tmp, |path| {
            format(path, u64::from(self.default_gib()) * GIB, self.label())
        })?;
        Ok(template)
    }

    /// Capacity in whole GiB and bytes allocated on the host, from the same metadata.
    /// Blocks shared with clones count in full.
    pub fn usage(self, dir: &Path) -> io::Result<(Option<u32>, u64)> {
        let meta = fs::metadata(self.path(dir))?;
        Ok((capacity_gib(meta.len()), meta.blocks() * 512))
    }

    /// Replaces the image of the stopped VM with a resized copy. Use `StoppedVm::resize`.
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

    /// Resize the private copy in a VM's creation directory. Failure discards
    /// that directory, so it needs no separate rollback copy.
    pub fn resize_unpublished(self, dir: &Path, size_gib: u32) -> Result<()> {
        if !self
            .needs_resize(dir, size_gib)
            .map_err(|e| err(format!("resize {}: {e}", self.name())))?
        {
            return Ok(());
        }
        resize_in_place(&self.path(dir), size_gib)
    }

    /// Whether the image, which must be a regular file, differs from `size_gib`.
    fn needs_resize(self, dir: &Path, size_gib: u32) -> Result<bool> {
        let meta = fs::symlink_metadata(self.path(dir))?;
        if !meta.is_file() {
            return Err(err("image must be a regular file"));
        }
        Ok(capacity_gib(meta.len()) != Some(size_gib))
    }
}

/// An interrupted tool may leave a temporary image, but never edits the active one.
fn stage_image(dest: &Path, tmp: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let result = build(tmp).and_then(|()| fs::rename(tmp, dest).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Creates a sparse ext4 image.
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

fn capacity_gib(bytes: u64) -> Option<u32> {
    u32::try_from(bytes / GIB)
        .ok()
        .filter(|&gib| gib != 0 && bytes.is_multiple_of(GIB))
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

/// Copies the file or directory tree `from` to the new path `to`, sharing blocks with
/// the source where the filesystem allows it.
pub fn clone(from: &Path, to: &Path) -> Result<()> {
    // One clonefile(2) clones a whole tree, many times faster than cp -c file by file.
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let src = CString::new(from.as_os_str().as_bytes())?;
        let dst = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both arguments are NUL-terminated paths that outlive the call.
        if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // Other file systems than APFS, or another volume.
        if !matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EXDEV)) {
            return Err(err(format!("clone {}: {e}", from.display())));
        }
    }
    let mut copy = Command::new("cp");
    copy.arg("-a");
    #[cfg(target_os = "linux")]
    copy.args(["--reflink=auto", "--sparse=always"]);
    #[cfg(target_os = "macos")]
    copy.arg("-c");
    check_command(copy.arg(from).arg(to))
}

/// Frees the blocks of zeros in `path`. APFS allocates small holes that a write past the
/// end of a file leaves, as tar does when it extracts a sparse file.
#[cfg(target_os = "macos")]
pub fn punch_zeros(path: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    static ZEROS: [u8; 4096] = [0; 4096];
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let fd = file.as_raw_fd();
    let punch = |start, end| {
        let hole = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: start,
            fp_length: end - start,
        };
        // SAFETY: `file` keeps the descriptor open, and F_PUNCHHOLE only reads `hole`.
        if start < end && unsafe { libc::fcntl(fd, libc::F_PUNCHHOLE, &hole) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    let mut buffer = vec![0; 1 << 20];
    // Only complete blocks can be released.
    let end = file.metadata()?.len() as libc::off_t;
    let end = end - end % ZEROS.len() as libc::off_t;
    let mut offset = 0;
    while offset < end {
        // SAFETY: `file` keeps the descriptor open.
        offset = unsafe { libc::lseek(fd, offset, libc::SEEK_DATA) };
        if offset < 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ENXIO) => break,
                _ => return Err(error),
            }
        }
        if offset >= end {
            break;
        }
        let read = buffer.len().min((end - offset) as usize);
        file.read_exact_at(&mut buffer[..read], offset as u64)?;
        let mut zeros = offset;
        for block in buffer[..read].chunks(ZEROS.len()) {
            let end = offset + ZEROS.len() as libc::off_t;
            if block != ZEROS {
                punch(zeros, offset)?;
                zeros = end;
            }
            offset = end;
        }
        punch(zeros, offset)?;
    }
    Ok(())
}

fn e2fs_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    if cfg!(target_os = "macos") {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let sbin = Path::new(HOMEBREW).join("e2fsprogs/sbin");
        if let Ok(path) = std::env::join_paths(std::env::split_paths(&path).chain([sbin])) {
            cmd.env("PATH", path);
        }
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn punching_zeros_preserves_data_across_chunks_and_a_partial_tail() {
        let dir = crate::scratch("punch");
        let path = dir.join("disk.img");
        let mut data = vec![0; (2 << 20) + 17];
        data[0] = 1;
        data[1 << 20] = 2;
        fs::write(&path, &data).unwrap();
        punch_zeros(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        assert!(fs::metadata(&path).unwrap().blocks() * 512 < 1 << 20);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_template_replaces_old_and_interrupted_ones() {
        let state = crate::scratch("templates");
        let templates = state.join(".templates");
        fs::create_dir(&templates).unwrap();
        let [old, interrupted, other] = [
            "overlay-20g-0.img",
            ".overlay-20g-0.img.1",
            "storage-10g-0.img",
        ]
        .map(|name| templates.join(name));
        for path in [&old, &interrupted, &other] {
            File::create(path).unwrap();
        }
        // The cleanup does not depend on mke2fs, which may be missing.
        let _ = Disk::Overlay.template(&state);
        assert!(!old.exists() && !interrupted.exists() && other.exists());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn capacity_is_measured_in_whole_gib() {
        assert_eq!(capacity_gib(0), None);
        assert_eq!(capacity_gib(GIB - 1), None);
        assert_eq!(capacity_gib(GIB + 1), None);
        assert_eq!(capacity_gib(2 * GIB), Some(2));
        assert_eq!(capacity_gib((u64::from(u32::MAX) + 1) * GIB), None);
    }
}
