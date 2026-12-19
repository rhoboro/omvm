//! The base that new VMs clone: an Alpine boot root and a read-only Ubuntu image
//! with OpenSSH and socat. Building it once spares every VM the package installation.
use crate::{
    FORMAT, Result, atomic_dir,
    disk::{self, check_command, successful},
    err, file,
    guest::{self, printable},
    lock::StateGuard,
    vmm,
};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

/// A release tarball for this host's architecture.
struct Download {
    /// The architecture's name in the URL.
    arch: &'static str,
    sha256: &'static str,
}

/// The boot root, which runs only the bootstrap (`guest/omvm-init`).
const ALPINE_VERSION: &str = "3.24.4";
#[cfg(target_arch = "aarch64")]
const ALPINE: Download = Download {
    arch: "aarch64",
    sha256: "4b14c18f7e90a063b61462ea1462a5732c154bf6adad594974fe6487cd98a8de",
};
#[cfg(target_arch = "x86_64")]
const ALPINE: Download = Download {
    arch: "x86_64",
    sha256: "cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012",
};
/// The system that users work in.
const UBUNTU_VERSION: &str = "26.04.1";
#[cfg(target_arch = "aarch64")]
const UBUNTU: Download = Download {
    arch: "arm64",
    sha256: "5a1906794ced63a71a8119c3f211ef5f0bbe0a243001b4bbd41fdf80c5b219fd",
};
#[cfg(target_arch = "x86_64")]
const UBUNTU: Download = Download {
    arch: "amd64",
    sha256: "a496a960472ce474a59590b8987d3a1135d3cbef1991f3b1abe8cacfea8bf85a",
};
/// The account that SSH logs in as, created in the base like on Ubuntu's cloud images.
pub const USER: &str = "ubuntu";
/// The ext4 label of the base disk.
pub const LABEL: &str = "omvm-base";
/// Sparse; Ubuntu with OpenSSH uses about 200 MiB. Without reflinks, each VM copies
/// what is allocated, so keep the journal and metadata small.
const DISK_BYTES: u64 = 512 << 20;
/// The last line the guest prints; libkrun also exits with status 0 if it panics.
pub const DONE: &str = "done";

/// The host directory that becomes the guest's boot root.
pub fn root(dir: &Path) -> PathBuf {
    dir.join("root")
}

/// The read-only image under the overlay.
pub fn disk(dir: &Path) -> PathBuf {
    dir.join("base.img")
}

/// The base's main package versions.
fn versions(dir: &Path) -> PathBuf {
    dir.join("versions")
}

/// Records `FORMAT` in a base or image directory.
fn format(dir: &Path) -> PathBuf {
    dir.join("format")
}

pub fn mark_format(dir: &Path) -> io::Result<()> {
    fs::write(format(dir), FORMAT)
}

/// Fails unless `dir`, a base or image directory, has this omvm's format.
pub fn check_format(dir: &Path, what: &str, fix: &str) -> Result<()> {
    if !fs::read_to_string(format(dir)).is_ok_and(|text| text == FORMAT) {
        return Err(err(format!(
            "{what} was written by an incompatible omvm; {fix}"
        )));
    }
    Ok(())
}

/// Clones the boot root and links the image between base, VM, and image directories.
/// Nothing writes a published image, so links share its blocks and page cache.
pub fn copy(from: &Path, to: &Path) -> Result<()> {
    disk::clone(&root(from), &root(to))?;
    fs::hard_link(disk(from), disk(to)).map_err(Into::into)
}

/// The base, built first if there is none.
pub fn ensure(state: &Path, shared: &StateGuard) -> Result<PathBuf> {
    let dir = dir(state);
    if !atomic_dir::restore(&dir, shared)? {
        build(state, shared)?;
    }
    check_format(&dir, "the base", "rebuild it with omvm init")?;
    let versions = fs::read_to_string(versions(&dir))?;
    eprintln!("Ubuntu base: {versions} (run omvm init to update)");
    Ok(dir)
}

/// Builds the base and replaces the current one; VMs keep their own clones.
pub fn build(state: &Path, shared: &StateGuard) -> Result<()> {
    eprintln!("Building the Ubuntu {UBUNTU_VERSION} base");
    atomic_dir::replace(&dir(state), shared, build_in)
        .map_err(|e| err(format!("could not build the Ubuntu base: {e}")))
}

fn dir(state: &Path) -> PathBuf {
    state.join(".base")
}

fn build_in(dir: &Path) -> Result<()> {
    let root = root(dir);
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
    disk::format(&disk(dir), DISK_BYTES, LABEL)?;
    let (stdout, log) = run_builder(dir)?;
    vmm::remove_nat_files(dir)?;
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let Some(text) = stdout.trim_end().strip_suffix(DONE) else {
        for line in stdout.lines().chain(String::from_utf8_lossy(&log).lines()) {
            eprintln!("{}", printable(line));
        }
        return Err(err("building the Ubuntu base failed"));
    };
    fs::write(versions(dir), printable(text.trim()))?;
    mark_format(dir)?;
    fs::remove_dir_all(inputs)?;
    prune_boot_root(&root).map_err(Into::into)
}

/// Applets in the Alpine boot root used by `guest/omvm-init`.
const BOOT_APPLETS: &[&str] = &[
    "ash",
    "busybox",
    "chgrp",
    "chmod",
    "chown",
    "chroot",
    "grep",
    "ip",
    "kill",
    "ln",
    "mkdir",
    "mount",
    "nsenter",
    "pivot_root",
    "sh",
    "sleep",
    "sync",
    "umount",
    "unshare",
];

/// Strips the Alpine boot root down to BusyBox, musl, the applets `omvm-init` uses,
/// and the mountpoint directories, so cloning and deleting VMs/images touches ~30
/// entries instead of ~400.
fn prune_boot_root(root: &Path) -> io::Result<()> {
    const KEEP_TOP: &[&str] = &[
        "bin", "dev", "lib", "mnt", "proc", "run", "sbin", "sys", "tmp", "usr",
    ];
    retain(root, |name| KEEP_TOP.contains(&name))?;
    retain(&root.join("usr"), |name| name == "bin" || name == "sbin")?;
    for dir in ["bin", "sbin", "usr/bin", "usr/sbin"] {
        retain(&root.join(dir), |name| BOOT_APPLETS.contains(&name))?;
    }
    retain(&root.join("lib"), |name| {
        name.starts_with("ld-musl-") || name.starts_with("libc.musl-")
    })
}

/// Removes the entries of `dir`, if it exists, whose names `keep` rejects.
fn retain(dir: &Path, keep: impl Fn(&str) -> bool) -> io::Result<()> {
    let Some(entries) = file::if_exists(fs::read_dir(dir))? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        if keep(&entry.file_name().to_string_lossy()) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Runs guest/omvm-build and returns its stdout and stderr. Echoes its
/// `omvm-build: ` progress lines; the rest is only shown if the build fails.
fn run_builder(dir: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    // In the foreground process group, so Ctrl-C stops it too.
    let mut child = vmm::command(&std::env::current_exe()?, "__build", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let mut log = Vec::new();
    for line in BufReader::new(child.stderr.take().expect("piped stderr")).split(b'\n') {
        let line = line?;
        if let Some(text) = String::from_utf8_lossy(&line).strip_prefix(guest::BUILD_PROGRESS) {
            eprintln!("base: {}", printable(text));
        }
        log.extend_from_slice(&line);
        log.push(b'\n');
    }
    let stdout = reader.join().expect("builder stdout reader panicked")?;
    // libkrun exits with status 0 even if the guest panics; the caller checks stdout.
    child.wait()?;
    Ok((stdout, log))
}

fn alpine_url() -> String {
    let arch = ALPINE.arch;
    let (branch, _) = ALPINE_VERSION.rsplit_once('.').expect("three-part version");
    format!(
        "https://dl-cdn.alpinelinux.org/alpine/v{branch}/releases/{arch}/alpine-minirootfs-{ALPINE_VERSION}-{arch}.tar.gz"
    )
}

fn ubuntu_url() -> String {
    let arch = UBUNTU.arch;
    let (release, _) = UBUNTU_VERSION.rsplit_once('.').expect("three-part version");
    format!(
        "https://cdimage.ubuntu.com/ubuntu-base/releases/{release}/release/ubuntu-base-{UBUNTU_VERSION}-base-{arch}.tar.gz"
    )
}

fn download(target: &Path, url: &str, sha: &str) -> Result<()> {
    check_command(
        Command::new("curl")
            .args(["-fLsS", "--retry", "2", "--max-time", "120", "-o"])
            .arg(target)
            .arg(url),
    )?;
    if !checksum_matches(target, sha)? {
        return Err(err(format!("checksum mismatch: {url}")));
    }
    Ok(())
}

fn checksum_matches(path: &Path, expected: &str) -> Result<bool> {
    #[cfg(target_os = "linux")]
    let (program, args): (&str, &[&str]) = ("sha256sum", &[]);
    #[cfg(target_os = "macos")]
    let (program, args) = ("shasum", &["-a", "256"][..]);
    let out = Command::new(program).args(args).arg(path).output()?;
    successful(program, out.status)?;
    Ok(String::from_utf8(out.stdout)?.split_whitespace().next() == Some(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_format_is_accepted() {
        let dir = crate::scratch("format");
        let check = || check_format(&dir, "the base", "rebuild it");
        let e = check().unwrap_err();
        assert_eq!(
            e.to_string(),
            "the base was written by an incompatible omvm; rebuild it"
        );
        fs::write(format(&dir), "omvm-0").unwrap();
        assert!(check().is_err());
        mark_format(&dir).unwrap();
        check().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
