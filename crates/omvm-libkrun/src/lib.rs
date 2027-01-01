//! Safe wrapper over the parts of libkrun's C API that omvm uses.
//!
//! ABI: upstream libkrun 2.x from [`MIN_VERSION`] (BLK=1 NET=1) with its guest init library
//! (libkrun_init.so.0 / libkrun_init.0.dylib) and libkrunfw.so.6 / libkrunfw.6.dylib.
//! The libraries are loaded at runtime, so only the worker needs them.
mod dl;

use libc::{c_int, c_void};
use std::error::Error;
use std::os::fd::{IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// An opaque libkrun object. Configuration objects are consumed by the object they are
/// added to, and the worker exits with the VM, so none is destroyed.
type Handle = *mut c_void;
/// Where a failed call stores its error object.
type ErrorOut = *mut Handle;

/// `KrunStr`, `KrunBytes` and `KrunPath`: a pointer and a length, without a NUL.
#[repr(C)]
#[derive(Clone, Copy)]
struct Bytes {
    data: *const u8,
    len: usize,
}

fn bytes(b: &[u8]) -> Bytes {
    Bytes {
        data: b.as_ptr(),
        len: b.len(),
    }
}

fn path(p: &Path) -> Bytes {
    bytes(p.as_os_str().as_bytes())
}

fn checked_handle(op: &str, handle: Handle) -> Result<Handle> {
    (!handle.is_null())
        .then_some(handle)
        .ok_or_else(|| format!("{op}: failed").into())
}

/// NET_FEATURE_GUEST_CSUM | NET_FEATURE_GUEST_TSO4 for every NIC: without a TSO feature,
/// the guest's receive buffers hold only 1500-byte frames, and MTUs above 1500 lose them.
const NET_FEATURES: u32 = (1 << 1) | (1 << 7);
/// The guest's vsock CID: the first one that vsock does not reserve.
const GUEST_CID: u64 = 3;
/// The tag the kernel mounts as its root.
const ROOT_TAG: &str = "/dev/root";

/// The oldest libkrun release with the API and behavior omvm relies on.
const MIN_VERSION: [u32; 3] = [2, 0, 0];
/// The releases that `check_version` accepts, for error messages.
const SUPPORTED: &str = "libkrun 2.0.0 or a later 2.x";

#[cfg(target_os = "linux")]
const SONAME: &std::ffi::CStr = c"libkrun.so.2";
#[cfg(target_os = "macos")]
const SONAME: &std::ffi::CStr = c"libkrun.2.dylib";
#[cfg(target_os = "linux")]
const INIT_SONAME: &std::ffi::CStr = c"libkrun_init.so.0";
#[cfg(target_os = "macos")]
const INIT_SONAME: &std::ffi::CStr = c"libkrun_init.0.dylib";

/// Declares the functions of one library as fields of `$api` and loads each with dlsym.
macro_rules! api {
    ($api:ident { $($(#[$attr:meta])* fn $name:ident($($arg:ty),*) $(-> $ret:ty)?;)* }) => {
        struct $api { $($(#[$attr])* $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl $api {
            /// `handle` must be an open handle to the library of a `SUPPORTED` release.
            unsafe fn load(handle: *mut c_void) -> Result<Self> {
                Ok(Self { $($(#[$attr])* $name:
                    // SAFETY: names and signatures mirror include/libkrun.h and
                    // include/libkrun_init.h in `SUPPORTED` releases.
                    unsafe { dl::symbol(handle, concat!(stringify!($name), "\0"),
                        "install libkrun built with NET=1 BLK=1")? },
                )* })
            }
        }
    }
}
api!(Krun {
    fn krun_init_log(c_int, u32, u32, u32, ErrorOut) -> u64;
    fn krun_error_message(Handle, *const VtableHandle);
    fn krun_payload_load_krunfw(ErrorOut) -> Handle;
    fn krun_payload_append_cmdline(Handle, Bytes);
    fn krun_fs_overlay_new() -> Handle;
    fn krun_fs_overlay_add_file(Handle, Bytes, Bytes, u32, bool, ErrorOut) -> u64;
    fn krun_fs_device_new_read_only(Bytes, Bytes, ErrorOut) -> Handle;
    fn krun_fs_device_set_cache_policy(Handle, u32, ErrorOut) -> u64;
    fn krun_fs_device_set_overlay(Handle, Handle);
    fn krun_console_device_builder() -> Handle;
    fn krun_console_builder_add_default_console(Handle, c_int, c_int, c_int, ErrorOut) -> u64;
    fn krun_console_builder_build(Handle, ErrorOut) -> Handle;
    fn krun_rng_device_new(ErrorOut) -> Handle;
    fn krun_balloon_device_new(ErrorOut) -> Handle;
    fn krun_balloon_device_set_free_page_reporting_mode(Handle, u32);
    fn krun_vsock_device_new(u64, u32, ErrorOut) -> Handle;
    fn krun_vsock_device_add_unix_port(Handle, u32, Bytes, bool);
    fn krun_block_device_new(Bytes, Bytes, u32, ErrorOut) -> Handle;
    fn krun_block_device_set_read_only(Handle, bool);
    fn krun_net_device_new_unixgram_fd(Bytes, c_int, *const u8, u32, u32, ErrorOut) -> Handle;
    fn krun_mmio_device_manager_new() -> Handle;
    fn krun_mmio_device_manager_add(Handle, Handle);
    fn krun_vmm_builder_new() -> Handle;
    fn krun_vmm_builder_vcpus(Handle, u8, ErrorOut) -> u64;
    fn krun_vmm_builder_ram_mib(Handle, u32, ErrorOut) -> u64;
    fn krun_vmm_builder_nested_virt(Handle, bool);
    #[cfg(target_os = "linux")]
    fn krun_vmm_builder_transparent_huge_pages(Handle, bool, ErrorOut) -> u64;
    fn krun_vmm_builder_payload(Handle, Handle);
    fn krun_vmm_builder_devices(Handle, Handle);
    fn krun_vmm_builder_build(Handle, ErrorOut) -> Handle;
    fn krun_vmm_run_and_exit(Handle, ErrorOut) -> u64;
});
api!(Init {
    fn krun_init_error_message(Handle, *const VtableHandle);
    fn krun_init_config_builder() -> Handle;
    fn krun_init_builder_arg(Handle, Bytes);
    fn krun_init_builder_build(Handle) -> Handle;
    fn krun_init_config_apply(Handle, Handle, Handle, ErrorOut) -> u64;
});

/// `KRUN_PUSH_STR_TYPE_TAG` and `KRUN_INIT_PUSH_STR_TYPE_TAG`.
const PUSH_STR: u32 = 16777228;
const INIT_PUSH_STR: u32 = 33554433;

/// `KrunPushStrVtable`: receives an error message in pieces.
#[repr(C)]
struct PushStrVtable {
    num_slots: u16,
    reserved1: u16,
    reserved2: u32,
    drop: Option<unsafe extern "C" fn(*mut c_void)>,
    push: unsafe extern "C" fn(*mut c_void, Bytes) -> bool,
}

/// `KrunVtableHandle`, as `KRUN_TEMP_OBJ` builds it for a borrowed callback object.
#[repr(C)]
struct VtableHandle {
    type_tag: u32,
    metadata: u32,
    vtable: *const PushStrVtable,
    user_data: *mut c_void,
}

unsafe extern "C" fn push(message: *mut c_void, piece: Bytes) -> bool {
    if message.is_null() {
        return false;
    }
    if piece.len == 0 {
        return true;
    }
    if piece.data.is_null() {
        return false;
    }
    // SAFETY: `message` is the Vec that `describe` lends for this call, and libkrun
    // passes a valid string.
    unsafe {
        (*message.cast::<Vec<u8>>())
            .extend_from_slice(std::slice::from_raw_parts(piece.data, piece.len))
    };
    true
}

static PUSH_VTABLE: PushStrVtable = PushStrVtable {
    num_slots: 1,
    reserved1: 0,
    reserved2: 0,
    drop: None,
    push,
};

/// A call's outcome: a handle that is null, or a `KrunResult` that is not 0, on failure.
trait Outcome: Copy {
    fn failed(self) -> bool;
}
impl Outcome for Handle {
    fn failed(self) -> bool {
        self.is_null()
    }
}
impl Outcome for u64 {
    fn failed(self) -> bool {
        self != 0
    }
}

/// Runs `call` with an error slot and turns a failure into an error that starts with `op`.
/// `message` writes an error object of the library, with callback objects tagged `tag`.
fn checked<T: Outcome>(
    op: &str,
    message: unsafe extern "C" fn(Handle, *const VtableHandle),
    tag: u32,
    call: impl FnOnce(ErrorOut) -> T,
) -> Result<T> {
    let mut error = ptr::null_mut();
    let outcome = call(&mut error);
    if !outcome.failed() {
        return Ok(outcome);
    }
    if error.is_null() {
        return Err(format!("{op}: failed").into());
    }
    let mut text = Vec::new();
    let writer = VtableHandle {
        type_tag: tag,
        metadata: 0,
        vtable: &PUSH_VTABLE,
        user_data: (&raw mut text).cast(),
    };
    // SAFETY: error is the library's live error object and writer outlives the call.
    unsafe { message(error, &writer) };
    Err(format!("{op}: {}", String::from_utf8_lossy(&text)).into())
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
    Err(format!("{} is not supported; install {SUPPORTED}", file.display()).into())
}

/// Parses `MAJOR.MINOR.PATCH`.
fn parse_version(version: &str) -> Option<[u32; 3]> {
    let (major, rest) = version.split_once('.')?;
    let (minor, patch) = rest.split_once('.')?;
    Some([
        major.parse().ok()?,
        minor.parse().ok()?,
        patch.parse().ok()?,
    ])
}

impl Krun {
    fn check<T: Outcome>(&self, op: &str, call: impl FnOnce(ErrorOut) -> T) -> Result<T> {
        checked(op, self.krun_error_message, PUSH_STR, call)
    }
}

/// What the guest may do with a disk.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// The side that opens the connections of a mapped vsock port.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Client {
    /// libkrun creates the Unix socket.
    Host,
    /// The Unix socket must already exist.
    Guest,
}

/// One libkrun VM configuration. libkrun copies every string argument during
/// the call, so the temporary strings below may be dropped right after.
pub struct Context {
    krun: Krun,
    init: Init,
    vmm: Handle,
    payload: Handle,
    devices: Handle,
    /// Added to `devices` at `start`, after every port is mapped.
    vsock: Handle,
    nics: u32,
}

#[expect(
    clippy::undocumented_unsafe_blocks,
    reason = "every call passes live handles of the loaded library and arguments that outlive the call"
)]
impl Context {
    pub fn new() -> Result<Self> {
        let handle = dl::open(SONAME).map_err(|e| format!("load {SUPPORTED}: {e}"))?;
        // Check the installed version before resolving symbols absent in other releases.
        // SAFETY: krun_vmm_builder_new has this signature in libkrun's ABI 2.
        let vmm_builder_new: unsafe extern "C" fn() -> Handle = unsafe {
            dl::symbol(
                handle,
                "krun_vmm_builder_new\0",
                &format!("install {SUPPORTED}"),
            )?
        };
        check_version(&dl::file(vmm_builder_new as *const c_void)?)?;
        // SAFETY: the handle came from dlopen and the version check passed.
        let krun = unsafe { Krun::load(handle) }?;
        let init = dl::open(INIT_SONAME)
            .map_err(|e| format!("load libkrun_init from {SUPPORTED}: {e}"))?;
        // SAFETY: libkrun_init.so.0 comes with libkrun 2.
        let init = unsafe { Init::load(init) }?;
        let vmm = checked_handle("create VMM builder", unsafe {
            (krun.krun_vmm_builder_new)()
        })?;
        let devices = checked_handle("create MMIO device manager", unsafe {
            (krun.krun_mmio_device_manager_new)()
        })?;
        // Warnings and errors, without colors, written to the worker's console log.
        const WARN: u32 = 2;
        const NO_COLOR: u32 = 2;
        krun.check("log level", |e| unsafe {
            (krun.krun_init_log)(libc::STDERR_FILENO, WARN, NO_COLOR, 0, e)
        })?;
        let payload = krun.check("load libkrunfw 6", |e| unsafe {
            (krun.krun_payload_load_krunfw)(e)
        })?;
        // The guest's output goes to the worker's stdout and stderr.
        let console = checked_handle("create console builder", unsafe {
            (krun.krun_console_device_builder)()
        })?;
        krun.check("add console", |e| unsafe {
            (krun.krun_console_builder_add_default_console)(
                console,
                libc::STDIN_FILENO,
                libc::STDOUT_FILENO,
                libc::STDERR_FILENO,
                e,
            )
        })?;
        let console = krun.check("add console", |e| unsafe {
            (krun.krun_console_builder_build)(console, e)
        })?;
        let rng = krun.check("add entropy device", |e| unsafe {
            (krun.krun_rng_device_new)(e)
        })?;
        // No TSI: without a NIC the guest has no IP networking.
        let vsock = krun.check("add vsock", |e| unsafe {
            (krun.krun_vsock_device_new)(GUEST_CID, 0, e)
        })?;
        let mut ctx = Self {
            krun,
            init,
            vmm,
            payload,
            devices,
            vsock,
            nics: 0,
        };
        ctx.add_device(console);
        ctx.add_device(rng);
        Ok(ctx)
    }

    fn add_device(&mut self, device: Handle) {
        unsafe { (self.krun.krun_mmio_device_manager_add)(self.devices, device) }
    }

    pub fn set_resources(&mut self, cpus: u8, mem_mib: u32) -> Result<()> {
        self.krun.check("configure VM", |e| unsafe {
            (self.krun.krun_vmm_builder_vcpus)(self.vmm, cpus, e)
        })?;
        self.krun.check("configure VM", |e| unsafe {
            (self.krun.krun_vmm_builder_ram_mib)(self.vmm, mem_mib, e)
        })?;
        // Fewer page faults on guest memory: `start` is about 7% faster on x86_64 in nested
        // KVM. Building the VM fails on a kernel without transparent huge pages.
        #[cfg(target_os = "linux")]
        if Path::new("/sys/kernel/mm/transparent_hugepage").exists() {
            self.krun.check("use huge pages", |e| unsafe {
                (self.krun.krun_vmm_builder_transparent_huge_pages)(self.vmm, true, e)
            })?;
        }
        Ok(())
    }

    /// Gives memory that the guest frees back to the host. macOS otherwise keeps every
    /// page the guest has written to; other hosts already do this and ignore the mode.
    pub fn reclaim_free_memory(&mut self) -> Result<()> {
        const REPLACE: u32 = 1;
        let balloon = self.krun.check("enable memory reclaim", |e| unsafe {
            (self.krun.krun_balloon_device_new)(e)
        })?;
        unsafe { (self.krun.krun_balloon_device_set_free_page_reporting_mode)(balloon, REPLACE) };
        self.add_device(balloon);
        Ok(())
    }

    /// Boots with `dir` as the read-only root over virtio-fs and runs the file `/init`
    /// with `data`, hiding a host file of the same name, as the workload of libkrun's
    /// init. The kernel consumes the `kernel_params` it knows.
    pub fn set_root(
        &mut self,
        dir: &Path,
        init: &str,
        data: &'static [u8],
        kernel_params: &[&str],
    ) -> Result<()> {
        let overlay = checked_handle("create filesystem overlay", unsafe {
            (self.krun.krun_fs_overlay_new)()
        })?;
        self.krun
            .check(&format!("add {init} to the root"), |e| unsafe {
                (self.krun.krun_fs_overlay_add_file)(
                    overlay,
                    bytes(init.as_bytes()),
                    bytes(data),
                    0o700,
                    false,
                    e,
                )
            })?;
        let config = checked_handle("create guest init builder", unsafe {
            (self.init.krun_init_config_builder)()
        })?;
        let program = format!("/{init}");
        unsafe { (self.init.krun_init_builder_arg)(config, bytes(program.as_bytes())) };
        // Not destroyed: the overlay borrows the config for the life of the VM.
        let config = checked_handle("build guest init", unsafe {
            (self.init.krun_init_builder_build)(config)
        })?;
        checked(
            "set guest init",
            self.init.krun_init_error_message,
            INIT_PUSH_STR,
            |e| unsafe { (self.init.krun_init_config_apply)(config, overlay, self.payload, e) },
        )?;
        for param in kernel_params {
            unsafe {
                (self.krun.krun_payload_append_cmdline)(self.payload, bytes(param.as_bytes()))
            };
        }
        let root = self
            .krun
            .check(&format!("share {}", dir.display()), |e| unsafe {
                (self.krun.krun_fs_device_new_read_only)(bytes(ROOT_TAG.as_bytes()), path(dir), e)
            })?;
        // Nothing changes `dir` while the VM runs, so the guest keeps file data across
        // opens instead of reading BusyBox again for each command.
        const ALWAYS: u32 = 2;
        self.krun.check("cache the root", |e| unsafe {
            (self.krun.krun_fs_device_set_cache_policy)(root, ALWAYS, e)
        })?;
        unsafe { (self.krun.krun_fs_device_set_overlay)(root, overlay) };
        self.add_device(root);
        Ok(())
    }

    /// Attaches a raw disk image as a virtio-blk device.
    pub fn add_disk(&mut self, name: &str, disk: &Path, access: Access) -> Result<()> {
        const RAW: u32 = 0;
        let device = self.krun.check(&format!("attach {name}"), |e| unsafe {
            (self.krun.krun_block_device_new)(bytes(name.as_bytes()), path(disk), RAW, e)
        })?;
        let read_only = access == Access::ReadOnly;
        unsafe { (self.krun.krun_block_device_set_read_only)(device, read_only) };
        self.add_device(device);
        Ok(())
    }

    /// Connects the guest's vsock `port` to a host Unix socket, to which `client` connects.
    pub fn map_vsock_port(&mut self, port: u32, socket: &Path, client: Client) {
        let listen = client == Client::Host;
        unsafe {
            (self.krun.krun_vsock_device_add_unix_port)(self.vsock, port, path(socket), listen)
        }
    }

    /// Adds a virtio-net device with `mac`, whose frames go through `socket`, a datagram
    /// socket, one frame each. libkrun sends no handshake on a socket it is given
    /// (`NET_FLAG_VFKIT` applies only to a path).
    pub fn add_net(&mut self, socket: OwnedFd, mac: [u8; 6]) -> Result<()> {
        let id = format!("net{}", self.nics);
        self.nics += 1;
        // libkrun owns the fd from the call on, also on failure.
        let fd = socket.into_raw_fd();
        let device = self.krun.check("attach virtio-net", |e| unsafe {
            (self.krun.krun_net_device_new_unixgram_fd)(
                bytes(id.as_bytes()),
                fd,
                mac.as_ptr(),
                NET_FEATURES,
                0,
                e,
            )
        })?;
        self.add_device(device);
        Ok(())
    }

    /// Requests nested virtualization. Whether the guest gets /dev/kvm depends
    /// on the host (Apple M3 and macOS 15 or later, or nested KVM on Linux).
    pub fn enable_nested_virt(&mut self) {
        unsafe { (self.krun.krun_vmm_builder_nested_virt)(self.vmm, true) }
    }

    /// Boots the VM. On success libkrun exits the process when the guest powers
    /// off, so this only returns on failure.
    pub fn start(mut self) -> Result<()> {
        self.add_device(self.vsock);
        unsafe {
            (self.krun.krun_vmm_builder_payload)(self.vmm, self.payload);
            (self.krun.krun_vmm_builder_devices)(self.vmm, self.devices);
        }
        let vmm = self
            .krun
            .check("build VM (check hypervisor access)", |e| unsafe {
                (self.krun.krun_vmm_builder_build)(self.vmm, e)
            })?;
        self.krun.check("enter VM", |e| unsafe {
            (self.krun.krun_vmm_run_and_exit)(vmm, e)
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_ffi_handles_are_errors() {
        assert!(checked_handle("create", ptr::null_mut()).is_err());
        let handle = 1usize as Handle;
        assert_eq!(checked_handle("create", handle).unwrap(), handle);
    }

    #[test]
    fn versions_come_from_installed_file_names() {
        for ok in [
            "libkrun.so.2.0.0",
            "libkrun.2.0.0.dylib",
            "libkrun.2.0.10.dylib",
            "libkrun.so.2.1.0",
        ] {
            check_version(Path::new(ok)).unwrap();
        }
        for bad in [
            "libkrun.so.1.19.8",
            "libkrun.1.20.0.dylib",
            "libkrun.2.0.dylib",
            "libkrun.so.3.0.0",
            "libkrun.2.0.0.1.dylib",
            "libkrun.so.2",
            "libkrun.dylib",
        ] {
            assert!(check_version(Path::new(bad)).is_err(), "{bad}");
        }
    }
}
