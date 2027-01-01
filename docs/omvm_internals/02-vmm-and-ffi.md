# Chapter 2: The VMM Worker and Dynamic Library Loading — `src/vmm/` and `crates/omvm-libkrun`

English | [日本語](../ja/omvm_internals/02-vmm-and-ffi.md)

This chapter examines the worker process (`omvm __worker`) that runs a single virtual machine. We will look at how `crates/omvm-libkrun` dynamically loads the `libkrun` C shared library at runtime, how `src/vmm/mod.rs` wires up the VM's hardware and host channels, and how configuration variables are injected into the guest's `/omvm-init` script entirely in memory.

## 2.1 Background: Runtime Dynamic Loading and FFI

When calling a C library from Rust, the most common approach is link-time binding: passing `-lkrun` to the linker so the operating system's dynamic loader (`ld.so` on Linux, `dyld` on macOS) loads the shared library every time the binary starts.

Link-time binding has two drawbacks for a multi-role binary like `omvm`:

1. Startup overhead on non-VM commands: Running `omvm list`, `omvm --help`, `omvm __complete`, or `omvm __nat` does not touch `libkrun`, yet the dynamic linker would still locate, map, and relocate `libkrun` and `libkrunfw` on every invocation.
2. Hard failure when libraries are absent: If `libkrun` is not on the user's default library path, even `omvm --help` would abort in the dynamic loader before `main()` is reached.

Instead, `omvm` isolates `libkrun` in `crates/omvm-libkrun` and loads it at runtime using POSIX dynamic loading APIs—and only inside the processes that actually enter a VM (`__worker` and `__build`).

Four C functions form the foundation of this loader:

- `dlopen(path, flags)`: Maps a shared library into the current process and returns an opaque handle (`*mut c_void`). Passing `RTLD_NOW` resolves all undefined symbols immediately during `dlopen` (whereas `RTLD_LAZY` would defer missing-symbol failures until mid-execution).
- `dlsym(handle, symbol_name)`: Looks up the memory address (`*mut c_void`) of a function or variable exported by the library.
- `dlerror()`: Returns a human-readable string describing the most recent error from `dlopen` or `dlsym`.
- `dladdr(addr, info)`: A BSD/GNU extension that takes a memory address (such as a resolved function pointer) and populates a `Dl_info` struct containing the path of the shared object file (`dli_fname`) that defines it.

## 2.2 The Dynamic Loader (`crates/omvm-libkrun/src/dl.rs`)

`crates/omvm-libkrun/src/dl.rs` wraps these four functions:

```rust
// crates/omvm-libkrun/src/dl.rs
/// Opens a shared library and keeps it loaded until the process exits:
/// libkrun may still run threads after an error, so the handle is never closed.
/// The symbols are global: libkrun_init finds libkrun's in the process's namespace.
pub fn open(path: &CStr) -> Result<*mut c_void> {
    // SAFETY: path is NUL-terminated.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if !handle.is_null() {
        return Ok(handle);
    }
    // SAFETY: dlerror returns a thread-local message or null right after a failure.
    let why = unsafe { libc::dlerror() };
    if why.is_null() {
        return Err("unknown loader error".into());
    }
    // SAFETY: a non-null dlerror message is NUL-terminated.
    Err(unsafe { CStr::from_ptr(why) }
        .to_string_lossy()
        .into_owned()
        .into())
}

pub unsafe fn symbol<F: Copy>(handle: *mut c_void, name: &str, missing: &str) -> Result<F> {
    debug_assert!(name.ends_with('\0'));
    // SAFETY: handle came from dlopen and name is NUL-terminated.
    let p = unsafe { libc::dlsym(handle, name.as_ptr().cast()) };
    if p.is_null() {
        return Err(format!("missing {}; {missing}", name.trim_end_matches('\0')).into());
    }
    // SAFETY: the caller guarantees F matches the symbol's C signature.
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) })
}

/// The resolved file of the loaded library that defines `symbol`.
pub fn file(symbol: *const c_void) -> Result<PathBuf> {
    // SAFETY: Dl_info is plain data, valid as zeros.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: dladdr accepts any address and only writes to `info`.
    if unsafe { libc::dladdr(symbol, &mut info) } == 0 || info.dli_fname.is_null() {
        return Err("cannot find the file of a loaded library".into());
    }
    // SAFETY: dladdr points dli_fname at a NUL-terminated path that lives with the library.
    let path = unsafe { CStr::from_ptr(info.dli_fname) };
    Ok(Path::new(OsStr::from_bytes(path.to_bytes())).canonicalize()?)
}
```

The flags include `RTLD_GLOBAL`, which adds the library's symbols to the process-wide namespace. omvm loads two libraries: `libkrun` and its guest init library `libkrun_init`, which finds the `libkrun` functions it calls in that namespace.

Notice that there is no `Drop` implementation calling `dlclose`. If `libkrun` encounters an error during setup, background threads it spawned may still be running; unmapping the library's code pages with `dlclose` while those threads execute would trigger a segmentation fault. Because the worker process exists solely to run a single VM and exits immediately on failure, keeping the library mapped until process exit is both simpler and safer.

In `symbol()`, `std::mem::transmute_copy` converts the raw `*mut c_void` pointer into the caller-specified function pointer type `F` (for example, `unsafe extern "C" fn(u32) -> i32`). Rust's `std::mem::transmute` cannot be used directly on an unconstrained generic type parameter `F` because the compiler cannot statically prove that `F` has the same size as `*mut c_void` prior to monomorphization; `transmute_copy` with `F: Copy` sidesteps that limitation cleanly.

## 2.3 Wrapping `libkrun` and Checking Its Version (`crates/omvm-libkrun/src/lib.rs`)

### Generating the Function Table with a Declarative Macro

Resolving more than 30 C functions by hand would mean repeating each function's name and signature in both the struct definition and the `dl::symbol` call, inviting mismatches. Instead, `crates/omvm-libkrun/src/lib.rs` defines a small `api!` macro:

```rust
// crates/omvm-libkrun/src/lib.rs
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
    fn krun_fs_overlay_add_file(Handle, Bytes, Bytes, u32, bool, ErrorOut) -> u64;
    fn krun_fs_device_new_read_only(Bytes, Bytes, ErrorOut) -> Handle;
    fn krun_vsock_device_new(u64, u32, ErrorOut) -> Handle;
    fn krun_vmm_builder_new() -> Handle;
    fn krun_vmm_builder_build(Handle, ErrorOut) -> Handle;
    fn krun_vmm_run_and_exit(Handle, ErrorOut) -> u64;
    // ...
});
api!(Init {
    fn krun_init_error_message(Handle, *const VtableHandle);
    fn krun_init_config_builder() -> Handle;
    fn krun_init_builder_arg(Handle, Bytes);
    fn krun_init_builder_build(Handle) -> Handle;
    fn krun_init_config_apply(Handle, Handle, Handle, ErrorOut) -> u64;
});
```

Using `concat!(stringify!($name), "\0")` appends the NUL terminator at compile time, avoiding any heap allocation (`CString`) when looking up symbols.

`api!` runs once per library: `Krun` holds the functions of `libkrun`, and `Init` those of `libkrun_init`. `#[cfg]` attributes pass through, so a function that exists only on Linux is neither declared nor looked up on macOS.

### Turning Error Objects into Rust Errors

libkrun 2 represents the VM, its payload (the kernel), and each device as an opaque object behind a pointer (`Handle`). A call that can fail takes a slot for an error object as its last argument, and reports failure with a null handle or a non-zero `KrunResult`. The `Outcome` trait covers both, and `checked` turns a failure into a Rust error:

```rust
// crates/omvm-libkrun/src/lib.rs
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
```

The error object does not expose its text as a C string. `krun_error_message` instead passes it in pieces to a callback, `push`, which appends them to a `Vec<u8>`.

### Verifying the Installed Version via `dladdr`

`omvm` requires `libkrun` 2.0.0 or a later 2.x release. However, `libkrun`'s C API does not expose a function that returns its version number.

On both Linux and macOS, shared libraries are installed as versioned files (such as `libkrun.so.2.0.0` or `libkrun.2.0.0.dylib`), with the SONAME (`libkrun.so.2` or `libkrun.2.dylib`) as a symbolic link pointing to the real file. `Context::new` resolves `krun_vmm_builder_new` first and passes its address to `dl::file`, which calls `dladdr` and `canonicalize()` to discover the real filename on disk:

```rust
// crates/omvm-libkrun/src/lib.rs
const MIN_VERSION: [u32; 3] = [2, 0, 0];
const SUPPORTED: &str = "libkrun 2.0.0 or a later 2.x";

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
```

`check_version` runs before `Krun::load` looks up the remaining symbols. Without any libkrun 2, such as when only 1.x is installed, `dlopen` of the SONAME fails first, and that error names the supported versions.

### Configuring `Context`

`Context::new` loads both libraries and creates the objects every VM needs:

```rust
// crates/omvm-libkrun/src/lib.rs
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
        // ... creates the console and the entropy device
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
```

libkrun 2 attaches only the devices it is given, so the console, the entropy device, and vsock are all added explicitly. The second argument of `krun_vsock_device_new` holds the flags of TSI (Transparent Socket Impersonation), which intercepts `AF_INET` sockets inside the guest kernel and proxies them through host sockets, including access to the host's `127.0.0.1`. Passing `0` keeps vsock available for SSH and control sockets, while a VM without a NIC cannot reach IP networks through TSI.

Two other methods on `Context` merit special attention:

```rust
// crates/omvm-libkrun/src/lib.rs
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
```

1. `reclaim_free_memory`: Enables virtio-balloon free page reporting in `REPLACE` mode. On macOS, without this setting, any guest physical memory page touched during a spike (such as unpacking archives or compiling) remains committed in the host worker process's RSS even after the guest kernel frees it.
2. `set_root`: Shares the boot root read-only over `virtio-fs` and puts an overlay on it.
   - `krun_fs_overlay_add_file` adds an in-memory byte slice (`data`) as a virtual file at the root of the mount. As we will see below, this is how the worker serves `/omvm-init`, complete with the VM's SSH keys and network configuration, without ever writing sensitive material to `<VM>/root/` on disk.
   - `krun_init_config_apply` adds libkrun's own init and its configuration to the same overlay and points the kernel at it. The configuration names `/omvm-init` as the workload.
   - The `Always` cache policy lets the guest keep file data across opens. The boot root does not change while the VM runs, so BusyBox is not read again for each command.

`start` hands the payload and the devices to the VM and enters it:

```rust
// crates/omvm-libkrun/src/lib.rs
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
```

## 2.4 The Worker Startup Sequence (`src/vmm/mod.rs`)

When `omvm __worker` starts, `vmm::worker` validates its lease descriptor, pins its binary, and calls `run`:

```rust
// src/vmm/mod.rs
/// Jumbo MTU reduces the per-frame cost on the NAT and private networks.
const MTU: u16 = 65520;
const AGENT_PORT: u32 = 6001;
const SSH_PORT: u32 = 22;
const CONTROL_PORT: u32 = 6002;
const FREEZE_PORT: u32 = 6003;
const ACTION_PORT: u32 = 6004;
/// The crypto self-tests delay every boot by about 40 ms, as in Kata Containers' guests.
const KERNEL_PARAMS: &[&str] = &["cryptomgr.notests=1"];

fn run(vm: &Vm, config_dir: &Path) -> Result<()> {
    let config = vm.config()?;
    let subnet = config.nat.then(NatSubnet::from_env).transpose()?;
    let rescue = vm.rescue().exists();
    let agent_socket = (config.ssh_agent && !rescue)
        .then(agent_socket)
        .transpose()?;
    let agent = agent_socket.is_some();
    let actions = config.actions && !rescue;
    // Bind NAT ports in parallel with libkrun setup.
    let nat = subnet
        .map(|subnet| nat::launch(vm.dir(), &config, subnet))
        .transpose()?;

    let mut ctx = Context::new()?;
    ctx.set_resources(config.cpu, config.mem)?;
    ctx.reclaim_free_memory()?;
    if config.nested {
        ctx.enable_nested_virt();
    }

    // Without an ownership record, only the current subnet's DNS line is recognized.
    // An invalid OMVM_NAT_SUBNET is ignored when NAT is off.
    let dns = subnet
        .or_else(|| NatSubnet::from_env().ok())
        .map(NatSubnet::gateway);
    let mut variables = boot_variables(subnet, dns, &vm.guest_config(), rescue, agent)?;
    if actions {
        variables.extend(action::start(
            vm,
            ACTION_PORT,
            config_dir,
            config.action_timeout,
        )?);
    }

    // Storage: the guest mounts these by tag and label in /omvm-init.
    for disk in Disk::ALL {
        ctx.add_disk(disk.name(), &disk.path(vm.dir()), Access::ReadWrite)?;
    }
    ctx.add_disk("base", &base::disk(vm.dir()), Access::ReadOnly)?;
    ctx.map_vsock_port(SSH_PORT, &vm.ssh_socket(), Client::Host);
    ctx.map_vsock_port(CONTROL_PORT, &vm.control_socket(), Client::Host);
    ctx.map_vsock_port(FREEZE_PORT, &vm.freeze_socket(), Client::Host);

    if let Some(host) = agent_socket {
        agent::serve(&vm.agent_socket(), host)?;
        ctx.map_vsock_port(AGENT_PORT, &vm.agent_socket(), Client::Guest);
    }
    if actions {
        ctx.map_vsock_port(ACTION_PORT, &vm.action_socket(), Client::Guest);
    }

    // The guest names NICs in the order they are added: the NAT's is eth0.
    let _nat = nat.map(|nat| nat.connect(&mut ctx)).transpose()?;
    // A rescue boot leaves the VM's root, and so its names, alone.
    if !rescue {
        variables.extend(lan::start(&mut ctx, vm)?);
    }
    set_root(&mut ctx, vm.dir(), guest::INIT, variables)?;
    ctx.start()
}
```

Several details in `run` are ordered for both correctness and speed:

1. Overlapping NAT startup with `libkrun` setup: `nat::launch` spawns the `omvm __nat` child process before `Context::new()` even calls `dlopen`. While the NAT child binds its host port-forwarding listeners in the background, the worker loads `libkrun` and configures disks and vsock ports, waiting for the NAT's readiness pipe only at `Pending::connect`.
2. Disk attachment: `overlay.img` and `storage.img` (`Disk::ALL`) are attached read-write (`Access::ReadWrite`), while `base.img` is attached read-only (`Access::ReadOnly`).
3. vsock port directionality:
   - Host-initiated ports (`22` -> `ssh.sock`, `6002` -> `ctl.sock`, `6003` -> `freeze.sock`) pass `Client::Host`, instructing `libkrun` to create and listen on the Unix sockets.
   - Guest-initiated ports (`6001` -> worker's `agent.sock`, `6004` -> worker's `action.sock`) pass `Client::Guest`, connecting guest vsock streams to existing Unix sockets on the host.
4. Deterministic NIC ordering: The Linux kernel names `virtio-net` interfaces in the order they are registered. Attaching the NAT NIC first guarantees it is always `eth0`. Private network NICs are attached afterwards (`eth1`, `eth2`, ...) and matched inside the guest by their MAC addresses.
5. `cryptomgr.notests=1`: Skips the Linux kernel's boot-time cryptographic algorithm self-tests, shaving roughly 40 ms off every VM boot, just as Kata Containers does.

Before calling `run`, `worker` also starts a thread that waits for `SIGTERM` (`stop_on_term`). It turns the signal into the stop request that `omvm stop` sends over `ctl.sock`, so the guest writes back its page cache before powering off. If the guest does not accept the request, such as while it boots, the worker exits at once. On macOS, `loginwindow` sends `SIGTERM` to a worker started over an app's SSH connection when that app quits while it is off under App Background Activity.

## 2.5 Serving `/omvm-init` from Memory with Embedded Variables (`src/guest.rs`)

When `/omvm-init` starts inside the guest, it needs to know disk labels, static IP addresses, vsock port numbers, the VM's SSH host key and authorized key, and any configured host actions or private networks.

Traditional VM managers pass configuration by mounting a cloud-init ISO image or a secondary `virtio-fs` directory. Adding another virtual device and running an extra `mount` inside the guest, however, adds milliseconds to the critical boot path.

Instead, `omvm` embeds the guest scripts into the binary at compile time via `include_str!`, splices shell variable assignments (`NAME='VALUE'`) immediately after the `#!/bin/sh` shebang line, and serves the resulting script from memory as `/omvm-init` using `krun_fs_overlay_add_file`:

```rust
// src/vmm/mod.rs
fn set_root(ctx: &mut Context, dir: &Path, script: &str, variables: Variables) -> Result<()> {
    // libkrun borrows the script for the lifetime of this worker process.
    let init = variables.after_shebang(script).leak();
    ctx.set_root(
        &base::root(dir),
        "omvm-init",
        init.as_bytes(),
        KERNEL_PARAMS,
    )
}
```

The variable injection and shell quoting live in `src/guest.rs`:

```rust
// src/guest.rs
/// A single word for the guest's shell, including empty arguments.
pub struct Quoted<'a>(pub &'a str);

impl Display for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('\'')?;
        let mut rest = self.0;
        while let Some((before, after)) = rest.split_once('\'') {
            f.write_str(before)?;
            f.write_str("'\\''")?;
            rest = after;
        }
        f.write_str(rest)?;
        f.write_char('\'')
    }
}

impl Variables {
    pub fn set(&mut self, variable: Variable, value: impl Display) {
        self.assignments.push((variable, value.to_string()));
    }

    /// `script` with these variables, as lines of `NAME=VALUE` quoted for the shell,
    /// right after its shebang.
    pub fn after_shebang(&self, script: &str) -> String {
        let (shebang, body) = script.split_once('\n').expect("guest script has a shebang");
        let mut text = format!("{shebang}\n");
        for (Variable(name), value) in &self.assignments {
            writeln!(text, "{name}={}", Quoted(value)).unwrap();
        }
        text.push_str(body);
        text
    }
}
```

In a POSIX shell, characters inside single quotes `'...'`—including `$`, backticks, backslashes, and newlines—are taken literally. The only character that cannot appear inside single quotes is a single quote itself, which `Quoted` escapes by closing the quote, inserting an escaped quote, and reopening the quote (`'\\''`). This allows arbitrary multiline strings, such as private keys or entire helper scripts (`ACTION_CLIENT` and `HOSTS_SCRIPT`), to be embedded safely as shell variables.

Furthermore, the unit tests in `src/guest.rs` scan every script in `guest/` for uppercase variable expansions (`$NAME` or `${NAME...}`) and assert that the set of variables read by each script matches the exact set of `Variable` constants provided by the host.

## 2.6 Hypervisor Entitlements and the Linker Wrapper on macOS

On Linux, any process with read/write access to `/dev/kvm` can create VMs. On macOS, calling `Hypervisor.framework` (and therefore `libkrun`) requires the executable binary to carry a code signature with the `com.apple.security.hypervisor` entitlement. Without it, the kernel rejects VM creation immediately.

To make `cargo build`, `cargo test`, and `cargo install --path .` produce ready-to-run binaries automatically, `.cargo/config.toml` routes linking on Apple silicon through `scripts/link-sign.sh`:

```toml
# .cargo/config.toml
[target.aarch64-apple-darwin]
linker = "scripts/link-sign.sh"
```

```sh
#!/bin/sh
# scripts/link-sign.sh
# macOS linker wrapper: link with cc, then ad-hoc sign the output with the
# Hypervisor entitlement. build.rs runs before linking, so it cannot sign the final binary.
set -eu
cc -Wl,-dead_strip -Wl,-x -Wl,-S -Wl,-no_adhoc_codesign "$@"

out=
prev=
for arg in "$@"; do
    if [ "$prev" = "-o" ]; then
        out=$arg
    fi
    prev=$arg
done
[ -n "$out" ] || exit 0

root=$(cd "$(dirname "$0")/.." && pwd)
codesign --force --sign - --entitlements "$root/macos-entitlements.plist" "$out"
```

A Cargo `build.rs` script runs before the final binary is linked, so it cannot sign the output executable. By wrapping the linker (`cc`), `link-sign.sh` links the binary, strips dead symbols at link time (`-Wl,-dead_strip -Wl,-x -Wl,-S`), and immediately applies an ad-hoc signature (`codesign --sign -`) with `macos-entitlements.plist`. This is also why `Cargo.toml` sets `strip = "none"` under `[profile.release]`: if `rustc` stripped the binary after linking, it would invalidate the signature applied by `link-sign.sh`.

In the next chapter, we cross into the guest to see what happens when the kernel executes `/omvm-init`.
