//! Safe wrapper over the parts of libkrun's C API that omvm uses.
//!
//! ABI: upstream libkrun 1.x from [`MIN_VERSION`] (BLK=1 NET=1, init-blob) with libkrunfw.so.5 /
//! libkrunfw.5.dylib. The library is loaded at runtime, so only the worker needs it.
mod dl;

use libc::{c_char, c_int, c_void};
use std::error::Error;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn err(message: impl Into<String>) -> Box<dyn Error> {
    message.into().into()
}

type Str = *const c_char;

/// NET_FEATURE_GUEST_CSUM | NET_FEATURE_GUEST_TSO4 for every NIC: without a TSO feature,
/// the guest's receive buffers hold only 1500-byte frames, and MTUs above 1500 lose them.
const NET_FEATURES: u32 = (1 << 1) | (1 << 7);

/// The oldest libkrun release with the API and behavior omvm relies on, such as
/// `krun_set_balloon_free_page_reporting_mode`. libkrun 2.0 will break the C API.
const MIN_VERSION: [u32; 3] = [1, 19, 8];
/// The releases that `check_version` accepts, for error messages.
const SUPPORTED: &str = "libkrun 1.19.8 or a later 1.x";

#[cfg(target_os = "linux")]
const SONAME: &CStr = c"libkrun.so.1";
#[cfg(target_os = "macos")]
const SONAME: &CStr = c"libkrun.1.dylib";

/// Declares the libkrun functions as fields of `Api` and loads each with dlsym.
/// Every libkrun function returns an i32: negative errno on failure.
macro_rules! api {
    ($($(#[$attr:meta])* fn $name:ident($($arg:ty),*);)*) => {
        struct Api { $($(#[$attr])* $name: unsafe extern "C" fn($($arg),*) -> i32,)* }
        impl Api {
            /// `handle` must be an open handle to a `SUPPORTED` libkrun.
            unsafe fn load(handle: *mut c_void) -> Result<Self> {
                Ok(Self { $($(#[$attr])* $name:
                    // SAFETY: names and signatures mirror include/libkrun.h in `SUPPORTED` releases.
                    unsafe { dl::symbol(handle, concat!(stringify!($name), "\0"),
                        "install libkrun built with NET=1 BLK=1")? },
                )* })
            }
        }
    }
}
api! {
    fn krun_set_log_level(u32);
    fn krun_set_vm_config(u32, u8, u32);
    fn krun_add_virtiofs3(u32, Str, Str, u64, bool);
    fn krun_fs_add_overlay_file(u32, Str, Str, *const u8, usize, u32, bool);
    fn krun_add_disk(u32, Str, Str, bool);
    fn krun_set_exec(u32, Str, *const Str, *const Str);
    fn krun_add_net_unixgram(u32, Str, c_int, *const u8, u32, u32);
    fn krun_disable_implicit_vsock(u32);
    fn krun_add_vsock(u32, u32);
    fn krun_add_vsock_port2(u32, u32, Str, bool);
    fn krun_start_enter(u32);
    fn krun_set_nested_virt(u32, bool);
    fn krun_set_balloon_free_page_reporting_mode(u32, u32);
}

/// libkrun has no version function, but its installed file names carry the full version.
fn check_version(file: &Path) -> Result<()> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let version = name
        .strip_prefix("libkrun.so.")
        .or_else(|| name.strip_prefix("libkrun.")?.strip_suffix(".dylib"));
    if version
        .and_then(parse_version)
        .is_some_and(|v| v[0] == MIN_VERSION[0] && v >= MIN_VERSION)
    {
        return Ok(());
    }
    Err(err(format!(
        "{} is not supported; install {SUPPORTED}",
        file.display()
    )))
}

/// Parses `MAJOR.MINOR.PATCH`.
fn parse_version(version: &str) -> Option<[u32; 3]> {
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts?.try_into().ok()
}

/// Converts libkrun's negative-errno convention into a Result.
fn checked(op: &str, rc: i32) -> Result<()> {
    if rc < 0 {
        return Err(err(format!("{op}: {}", io::Error::from_raw_os_error(-rc))));
    }
    Ok(())
}

fn cpath(p: &Path) -> Result<CString> {
    Ok(CString::new(p.as_os_str().as_bytes())?)
}

/// One libkrun VM configuration. libkrun copies every string argument during
/// the call, so the temporary C strings below may be dropped right after.
pub struct Context {
    api: Api,
    id: u32,
}

impl Context {
    pub fn new() -> Result<Self> {
        let handle = dl::open(SONAME).map_err(|e| err(format!("load {SUPPORTED}: {e}")))?;
        // Check the installed version before resolving symbols absent in older releases.
        // SAFETY: krun_create_ctx has this signature in libkrun's ABI 1.
        let create_ctx: unsafe extern "C" fn() -> i32 =
            unsafe { dl::symbol(handle, "krun_create_ctx\0", &format!("install {SUPPORTED}"))? };
        check_version(&dl::file(create_ctx as *const c_void)?)?;
        // SAFETY: the handle came from dlopen and the version check passed.
        let api = unsafe { Api::load(handle) }?;
        // 2 = warnings and errors, written to the worker's console log.
        checked("log level", unsafe { (api.krun_set_log_level)(2) })?;
        let id = unsafe { create_ctx() };
        checked("create libkrun context", id)?;
        let id = id as u32;
        // Without a NIC, the implicit vsock would give the guest IP networking via TSI.
        checked("disable implicit vsock", unsafe {
            (api.krun_disable_implicit_vsock)(id)
        })?;
        checked("add vsock without TSI", unsafe {
            (api.krun_add_vsock)(id, 0)
        })?;
        Ok(Self { api, id })
    }

    pub fn set_resources(&self, cpus: u8, mem_mib: u32) -> Result<()> {
        checked("configure VM", unsafe {
            (self.api.krun_set_vm_config)(self.id, cpus, mem_mib)
        })
    }

    /// Gives memory that the guest frees back to the host. macOS otherwise keeps every
    /// page the guest has written to; other hosts already do this and ignore the mode.
    pub fn reclaim_free_memory(&self) -> Result<()> {
        const REPLACE: u32 = 1;
        checked("enable memory reclaim", unsafe {
            (self.api.krun_set_balloon_free_page_reporting_mode)(self.id, REPLACE)
        })
    }

    /// Shares a host directory as a virtio-fs mount tagged `tag`.
    pub fn share_dir(&self, tag: &str, path: &Path) -> Result<()> {
        let ctag = CString::new(tag)?;
        let cpath = cpath(path)?;
        checked(&format!("share {} as {tag}", path.display()), unsafe {
            (self.api.krun_add_virtiofs3)(self.id, ctag.as_ptr(), cpath.as_ptr(), 0, true)
        })
    }

    /// Adds a read-only file `name` with `data` to the root of the virtio-fs mount `tag`,
    /// hiding a host file of the same name.
    pub fn add_file(&self, tag: &str, name: &str, data: &'static [u8], mode: u32) -> Result<()> {
        let ctag = CString::new(tag)?;
        let cname = CString::new(name)?;
        checked(&format!("add {name} to {tag}"), unsafe {
            (self.api.krun_fs_add_overlay_file)(
                self.id,
                ctag.as_ptr(),
                cname.as_ptr(),
                data.as_ptr(),
                data.len(),
                mode,
                false,
            )
        })
    }

    /// Attaches a raw disk image as a virtio-blk device.
    pub fn add_disk(&self, name: &str, path: &Path, read_only: bool) -> Result<()> {
        let cname = CString::new(name)?;
        let cpath = cpath(path)?;
        checked(&format!("attach {name}"), unsafe {
            (self.api.krun_add_disk)(self.id, cname.as_ptr(), cpath.as_ptr(), read_only)
        })
    }

    /// Runs `init` as the guest's first process with an empty environment,
    /// so host secrets are never copied into the guest. libkrun puts the
    /// environment on the kernel command line, so `kernel_params` go there; the
    /// kernel consumes the ones it knows.
    pub fn set_init(&self, init: &CStr, kernel_params: &[&CStr]) -> Result<()> {
        // libkrun reads envp up to its MAX_ARGS length even though the first
        // null entry terminates it, so back it with a full-size array.
        let mut envp = [ptr::null(); 4096];
        for (entry, param) in envp.iter_mut().zip(kernel_params) {
            *entry = param.as_ptr();
        }
        checked("set guest init", unsafe {
            (self.api.krun_set_exec)(self.id, init.as_ptr(), ptr::null(), envp.as_ptr())
        })
    }

    /// Connects the guest's vsock `port` to a host Unix socket. With `listen`,
    /// libkrun creates the socket and the host connects to the guest; otherwise
    /// the guest connects to an existing host socket.
    pub fn map_vsock_port(&self, port: u32, socket: &Path, listen: bool) -> Result<()> {
        let socket = cpath(socket)?;
        checked(
            &format!("map vsock port {port} to {}", socket.to_string_lossy()),
            unsafe { (self.api.krun_add_vsock_port2)(self.id, port, socket.as_ptr(), listen) },
        )
    }

    /// Adds a virtio-net device with `mac`, whose frames go through `socket`, a datagram
    /// socket, one frame each. libkrun sends no handshake on a socket it is given
    /// (`NET_FLAG_VFKIT` applies only to a path).
    pub fn add_net(&self, socket: OwnedFd, mac: [u8; 6]) -> Result<()> {
        checked("attach virtio-net", unsafe {
            (self.api.krun_add_net_unixgram)(
                self.id,
                ptr::null(),
                socket.as_raw_fd(),
                mac.as_ptr(),
                NET_FEATURES,
                0,
            )
        })?;
        let _ = socket.into_raw_fd(); // libkrun owns the fd after success.
        Ok(())
    }

    /// Requests nested virtualization. Whether the guest gets /dev/kvm depends
    /// on the host (Apple M3 and macOS 15 or later, or nested KVM on Linux).
    pub fn enable_nested_virt(&self) -> Result<()> {
        checked("enable nested virtualization", unsafe {
            (self.api.krun_set_nested_virt)(self.id, true)
        })
    }

    /// Boots the VM. On success libkrun exits the process when the guest powers
    /// off, so this only returns on failure.
    pub fn start(self) -> Result<()> {
        checked(
            "enter VM (check libkrunfw v5 and hypervisor access)",
            unsafe { (self.api.krun_start_enter)(self.id) },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_come_from_installed_file_names() {
        for ok in [
            "libkrun.so.1.19.8",
            "libkrun.1.19.8.dylib",
            "libkrun.1.19.10.dylib",
            "libkrun.so.1.20.0",
        ] {
            check_version(Path::new(ok)).unwrap();
        }
        for bad in [
            "libkrun.so.1.19.7",
            "libkrun.1.18.9.dylib",
            "libkrun.1.19.dylib",
            "libkrun.so.2.0.0",
            "libkrun.1.19.8.1.dylib",
            "libkrun.so.1",
            "libkrun.dylib",
        ] {
            assert!(check_version(Path::new(bad)).is_err(), "{bad}");
        }
    }
}
