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
pub fn open(path: &CStr) -> Result<*mut c_void> {
    // SAFETY: path is NUL-terminated.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if !handle.is_null() {
        return Ok(handle);
    }
    // SAFETY: dlerror returns a thread-local message or null right after a failure.
    let why = unsafe { libc::dlerror() };
    Err(err(if why.is_null() {
        "unknown loader error".into()
    } else {
        unsafe { CStr::from_ptr(why) }
            .to_string_lossy()
            .into_owned()
    }))
}

pub unsafe fn symbol<F: Copy>(handle: *mut c_void, name: &str, missing: &str) -> Result<F> {
    debug_assert!(name.ends_with('\0'));
    // SAFETY: handle came from dlopen and name is NUL-terminated.
    let p = unsafe { libc::dlsym(handle, name.as_ptr().cast()) };
    if p.is_null() {
        return Err(err(format!(
            "missing {}; {missing}",
            name.trim_end_matches('\0')
        )));
    }
    // SAFETY: the caller guarantees F matches the symbol's C signature.
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) })
}

/// The resolved file of the loaded library that defines `symbol`.
pub fn file(symbol: *const c_void) -> Result<PathBuf> {
    // SAFETY: Dl_info is plain data, and dladdr only writes to it.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    if unsafe { libc::dladdr(symbol, &mut info) } == 0 || info.dli_fname.is_null() {
        return Err(err("cannot find the file of a loaded library"));
    }
    // SAFETY: dladdr points dli_fname at a NUL-terminated path that lives with the library.
    let path = unsafe { CStr::from_ptr(info.dli_fname) };
    Ok(Path::new(OsStr::from_bytes(path.to_bytes())).canonicalize()?)
}
```

Notice that there is no `Drop` implementation calling `dlclose`. If `libkrun` encounters an error during setup, background threads it spawned may still be running; unmapping the library's code pages with `dlclose` while those threads execute would trigger a segmentation fault. Because the worker process exists solely to run a single VM and exits immediately on failure, keeping the library mapped until process exit is both simpler and safer.

In `symbol()`, `std::mem::transmute_copy` converts the raw `*mut c_void` pointer into the caller-specified function pointer type `F` (for example, `unsafe extern "C" fn(u32) -> i32`). Rust's `std::mem::transmute` cannot be used directly on an unconstrained generic type parameter `F` because the compiler cannot statically prove that `F` has the same size as `*mut c_void` prior to monomorphization; `transmute_copy` with `F: Copy` sidesteps that limitation cleanly.

## 2.3 Wrapping `libkrun` and Checking Its Version (`crates/omvm-libkrun/src/lib.rs`)

### Generating the Function Table with a Declarative Macro

Resolving a dozen C functions by hand would mean repeating each function's name and signature in both the struct definition and the `dl::symbol` call, inviting mismatches. Instead, `crates/omvm-libkrun/src/lib.rs` defines a small `api!` macro:

```rust
// crates/omvm-libkrun/src/lib.rs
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
```

Using `concat!(stringify!($name), "\0")` appends the NUL terminator at compile time, avoiding any heap allocation (`CString`) when looking up symbols.

### Verifying the Installed Version via `dladdr`

`omvm` requires `libkrun` 1.19.8 or a later 1.x release. However, `libkrun`'s C API does not expose a function that returns its version number.

On both Linux and macOS, shared libraries are installed as versioned files (such as `libkrun.so.1.19.8` or `libkrun.1.19.8.dylib`), with the SONAME (`libkrun.so.1` or `libkrun.1.dylib`) as a symbolic link pointing to the real file. `Context::new` resolves `krun_create_ctx`—a symbol present in every 1.x release—and passes its address to `dl::file`, which calls `dladdr` and `canonicalize()` to discover the real filename on disk:

```rust
// crates/omvm-libkrun/src/lib.rs
const MIN_VERSION: [u32; 3] = [1, 19, 8];
const SUPPORTED: &str = "libkrun 1.19.8 or a later 1.x";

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
```

Because `check_version` runs before `Api::load(handle)`, a user with an older `libkrun` gets a clear message (`libkrun.so.1.18.0 is not supported; install libkrun 1.19.8 or a later 1.x`) rather than a cryptic missing-symbol error.

### Configuring `Context` and Controlling `libkrun` Behavior

Let us examine how `Context` initializes the VM and configures its devices:

```rust
// crates/omvm-libkrun/src/lib.rs
impl Context {
    pub fn new() -> Result<Self> {
        let handle = dl::open(SONAME).map_err(|e| err(format!("load {SUPPORTED}: {e}")))?;
        let create_ctx: unsafe extern "C" fn() -> i32 =
            unsafe { dl::symbol(handle, "krun_create_ctx\0", &format!("install {SUPPORTED}"))? };
        check_version(&dl::file(create_ctx as *const c_void)?)?;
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
```

Why does `Context::new` call `krun_disable_implicit_vsock` followed immediately by `krun_add_vsock(id, 0)`?

`libkrun` has a feature called TSI (Transparent Socket Impersonation). When no `virtio-net` NIC is attached to a VM, `libkrun`'s default vsock device automatically enables TSI, which intercepts `AF_INET` sockets inside the guest kernel and proxies them directly through host sockets—including access to `127.0.0.1` on the host. If a user creates an offline VM with `omvm create --no-nat`, TSI would silently give the guest full network and host-loopback access. Disabling the implicit vsock device and adding a vsock device with feature flags set to `0` keeps `vsock` available for SSH and control sockets while guaranteeing that `--no-nat` truly isolates the guest.

Three other methods on `Context` merit special attention:

```rust
// crates/omvm-libkrun/src/lib.rs
    /// Gives memory that the guest frees back to the host. macOS otherwise keeps every
    /// page the guest has written to; other hosts already do this and ignore the mode.
    pub fn reclaim_free_memory(&self) -> Result<()> {
        const REPLACE: u32 = 1;
        checked("enable memory reclaim", unsafe {
            (self.api.krun_set_balloon_free_page_reporting_mode)(self.id, REPLACE)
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
```

1. `reclaim_free_memory`: Enables virtio-balloon free page reporting in `REPLACE` mode. On macOS, without this setting, any guest physical memory page touched during a spike (such as unpacking archives or compiling) remains committed in the host worker process's RSS even after the guest kernel frees it.
2. `add_file` (`krun_fs_add_overlay_file`): Overlays an in-memory byte slice (`data`) as a virtual file at the root of a `virtio-fs` mount. As we will see below, this is how the worker serves `/omvm-init`—complete with the VM's SSH keys and network configuration—without ever writing sensitive material to `<VM>/root/` on disk.
3. `set_init` (`krun_set_exec`): Sets the initial guest executable (`/omvm-init`). If a null pointer were passed for the `envp` parameter, `libkrun` would copy the host process's entire `environ` onto the guest kernel command line (`/proc/cmdline`), leaking host environment variables (such as API tokens) to every user in the guest. Instead, `set_init` passes an explicit array containing only `kernel_params`. Because `libkrun` iterates over `envp` up to its internal `MAX_ARGS` limit (4096) rather than stopping at the first null pointer, `envp` is backed by a full `[ptr::null(); 4096]` array on the stack.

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
const KERNEL_PARAMS: &[&CStr] = &[c"cryptomgr.notests=1"];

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
        .map(|subnet| nat::launch(&vm.dir(), &config.ports, subnet))
        .transpose()?;

    let ctx = Context::new()?;
    ctx.set_resources(config.cpu, config.mem)?;
    ctx.reclaim_free_memory()?;
    if config.nested {
        ctx.enable_nested_virt()?;
    }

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
        ctx.add_disk(disk.name(), &disk.path(&vm.dir()), false)?;
    }
    ctx.add_disk("base", &base::disk(&vm.dir()), true)?;
    ctx.map_vsock_port(SSH_PORT, &vm.ssh_socket(), true)?;
    ctx.map_vsock_port(CONTROL_PORT, &vm.control_socket(), true)?;
    ctx.map_vsock_port(FREEZE_PORT, &vm.freeze_socket(), true)?;

    if let Some(socket) = agent_socket {
        ctx.map_vsock_port(AGENT_PORT, &socket, false)?;
    }
    if actions {
        ctx.map_vsock_port(ACTION_PORT, &vm.action_socket(), false)?;
    }

    // The guest names NICs in the order they are added: the NAT's is eth0.
    let _nat = nat.map(|nat| nat.connect(&ctx)).transpose()?;
    // A rescue boot leaves the VM's root, and so its names, alone.
    if !rescue {
        variables.extend(lan::start(&ctx, vm)?);
    }
    set_root(&ctx, &vm.dir(), guest::INIT, variables)?;
    ctx.start()
}
```

Several details in `run` are ordered for both correctness and speed:

1. Overlapping NAT startup with `libkrun` setup: `nat::launch` spawns the `omvm __nat` child process before `Context::new()` even calls `dlopen`. While the NAT child binds its host port-forwarding listeners in the background, the worker loads `libkrun` and configures disks and vsock ports, waiting for the NAT's readiness pipe only at `Pending::connect`.
2. Disk attachment: `overlay.img` and `storage.img` (`Disk::ALL`) are attached read-write (`read_only = false`), while `base.img` is attached read-only (`read_only = true`).
3. vsock port directionality:
   - Host-initiated ports (`22` -> `ssh.sock`, `6002` -> `ctl.sock`, `6003` -> `freeze.sock`) pass `listen = true`, instructing `libkrun` to create and listen on the Unix sockets.
   - Guest-initiated ports (`6001` -> host `SSH_AUTH_SOCK`, `6004` -> worker's `action.sock`) pass `listen = false`, connecting guest vsock streams to existing Unix sockets on the host.
4. Deterministic NIC ordering: The Linux kernel names `virtio-net` interfaces in the order they are registered. Attaching the NAT NIC first guarantees it is always `eth0`. Private network NICs are attached afterwards (`eth1`, `eth2`, ...) and matched inside the guest by their MAC addresses.
5. `cryptomgr.notests=1`: Skips the Linux kernel's boot-time cryptographic algorithm self-tests, shaving roughly 40 ms off every VM boot, just as Kata Containers does.

## 2.5 Serving `/omvm-init` from Memory with Embedded Variables (`src/guest.rs`)

When `/omvm-init` starts inside the guest, it needs to know disk labels, static IP addresses, vsock port numbers, the VM's SSH host key and authorized key, and any configured host actions or private networks.

Traditional VM managers pass configuration by mounting a cloud-init ISO image or a secondary `virtio-fs` directory. Adding another virtual device and running an extra `mount` inside the guest, however, adds milliseconds to the critical boot path.

Instead, `omvm` embeds the guest scripts into the binary at compile time via `include_str!`, splices shell variable assignments (`NAME='VALUE'`) immediately after the `#!/bin/sh` shebang line, and serves the resulting script from memory as `/omvm-init` using `krun_fs_add_overlay_file`:

```rust
// src/vmm/mod.rs
fn set_root(ctx: &Context, dir: &Path, script: &str, variables: Variables) -> Result<()> {
    ctx.share_dir("/dev/root", &base::root(dir))?;
    // libkrun reads the script for the life of the VM, which is the life of this process.
    let init = variables.after_shebang(script).leak();
    ctx.add_file("/dev/root", "omvm-init", init.as_bytes(), 0o100700)?;
    ctx.set_init(c"/omvm-init", KERNEL_PARAMS)
}
```

The variable injection and shell quoting live in `src/guest.rs`:

```rust
// src/guest.rs
/// `s` as a single-quoted word for the guest's shell.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl Variables {
    pub fn set(&mut self, variable: Variable, value: impl Display) {
        let value = value.to_string();
        self.assignments.push(Assignment { variable, value });
    }

    /// `script` with these variables, as lines of `NAME=VALUE` quoted for the shell,
    /// right after its shebang.
    pub fn after_shebang(&self, script: &str) -> String {
        let (shebang, body) = script.split_once('\n').expect("guest script has a shebang");
        let mut text = format!("{shebang}\n");
        for assignment in &self.assignments {
            let value = quote(&assignment.value);
            let _ = writeln!(text, "{}={value}", assignment.variable.0);
        }
        text.push_str(body);
        text
    }
}
```

In a POSIX shell, characters inside single quotes `'...'`—including `$`, backticks, backslashes, and newlines—are taken literally. The only character that cannot appear inside single quotes is a single quote itself, which `quote()` escapes by closing the quote, inserting an escaped quote, and reopening the quote (`'\\''`). This allows arbitrary multiline strings, such as private keys or entire helper scripts (`ACTION_CLIENT` and `HOSTS_SCRIPT`), to be embedded safely as shell variables.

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
