# 第2章 VMM ワーカーと動的ライブラリ呼び出し — `src/vmm/` と `crates/omvm-libkrun`

[English](../../omvm_internals/02-vmm-and-ffi.md) | 日本語

本章では、1台の仮想マシンを実際に動かすワーカープロセス（`omvm __worker`）の実装を解説します。C 言語で書かれたインターフェースを持つ共有ライブラリ `libkrun` を `crates/omvm-libkrun` でどのように動的に読み込み、`src/vmm/mod.rs` で仮想マシンのハードウェア構成を組み立て、ゲストの最初のプロセス（`/omvm-init`）へと制御を渡しているのかを見ていきましょう。

## 2.1 周辺知識：共有ライブラリの動的ロードと FFI

Rust から C のライブラリを呼び出す場合、最も一般的な方法はコンパイル時にリンカへ `-lkrun` を渡し、プログラムの起動時に OS の動的リンカ（Linux の `ld.so`、macOS の `dyld`）に共有ライブラリをロードさせる方法です。

しかし、コンパイル時にリンクしてしまうと、`omvm --help` や `omvm list`、`omvm completion`、あるいは `omvm __nat` のように `libkrun` を必要としないプロセスを実行するだけでも、毎回 `libkrun` とその依存ライブラリ群がメモリにロードされます。さらに、もしユーザーの環境で `libkrun` のパスが通っていなければ、ヘルプを表示することさえできずに動的リンクエラーで異常終了してしまいます。

そこで `omvm` は、実際に VM を動かすワーカープロセス（`__worker` と `__build`）だけが、実行時にシステムコール（C ライブラリ関数）を通じて共有ライブラリを読み込む「実行時動的ロード（Dynamic Loading）」を採用し、その責務を独立したクレート `crates/omvm-libkrun` に切り出しています。

ここで使われる POSIX の3つの関数と、GNU/BSD 拡張の1つの関数を押さえておきましょう。

- `dlopen(path, flags)`：指定された共有ライブラリファイルをプロセスのアドレス空間に読み込み、不透明なハンドル（`*mut c_void`）を返します。`RTLD_NOW` フラグを渡すと、ライブラリ内の未解決シンボルをロード時にすべて解決します（遅延解決の `RTLD_LAZY` を使うと、依存ライブラリの不足が関数呼び出し時まで発覚せずプロセスの途中クラッシュを招くため、`RTLD_NOW` が使われています）。
- `dlsym(handle, symbol_name)`：ハンドルから指定された名前の関数や変数のメモリアドレス（`*mut c_void`）を検索して返します。
- `dlerror()`：直前の `dlopen` や `dlsym` が失敗した理由を表す文字列を返します。
- `dladdr(addr, info)`：あるメモリアドレス（関数ポインタなど）を渡すと、そのアドレスがどの共有ライブラリファイル（`dli_fname`）に属しているかを逆引きして教えてくれます。

## 2.2 動的ローダの実装（`crates/omvm-libkrun/src/dl.rs`）

`crates/omvm-libkrun/src/dl.rs` は、上記の動的ロード機構をラップしています。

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

フラグの `RTLD_GLOBAL` は、ライブラリのシンボルをプロセス全体の名前空間に加えます。omvm が読み込むライブラリは `libkrun` と、ゲスト用 init のライブラリ `libkrun_init` の2つで、`libkrun_init` は自分が呼ぶ `libkrun` の関数をこの名前空間から見つけます。

ここで `dlclose` を呼ぶ Drop 実装がないのは意図的な設計です。コメントにあるとおり、`libkrun` は初期化や起動の途中でエラーを返した場合でも内部でワーカースレッドを走らせ続けている可能性があり、そこで `dlclose` によってコード領域をアンマップするとセグメンテーション違反（SIGSEGV）を引き起こす恐れがあるためです。ワーカープロセスは VM ごとに独立したプロセスであり、エラーが起きればプロセス自体が終了するため、ハンドルを閉じる必要はありません。

また、`symbol` 関数では `*mut c_void`（生ポインタ）をジェネリックな関数ポインタ型 `F`（たとえば `unsafe extern "C" fn(u32) -> i32`）に変換するために `std::mem::transmute_copy` を使っています。Rust ではジェネリック型 `F` に対する直接の `transmute` はサイズ検査の制約でコンパイルできないため、`F: Copy` を制約とした上でポインタのビット表現をコピーしています。

## 2.3 `libkrun` のラッパーとバージョン検証（`crates/omvm-libkrun/src/lib.rs`）

続いて、`dl.rs` を使って `libkrun` の関数群を読み込む `crates/omvm-libkrun/src/lib.rs` を見ていきます。

### 宣言的マクロによる API テーブルの生成

30個を超える C 関数に対して手書きで構造体定義と `dl::symbol` の呼び出しを書くと、関数名のタイプミスやシグネチャの不一致が起きやすくなります。そこで `api!` マクロを使って、C ヘッダに対応する宣言から構造体とロード関数を一括生成しています。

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

`concat!(stringify!($name), "\0")` によって、コンパイル時に末尾に NUL バイトを付与した文字列リテラルが作られるため、実行時に `CString` をヒープ確保する必要すらありません。

`api!` はライブラリごとに1回ずつ使い、`Krun` が `libkrun` の関数を、`Init` が `libkrun_init` の関数を持ちます。`#[cfg]` 属性もそのまま引き継ぐため、Linux にしかない関数は macOS では宣言も検索もされません。

### エラーオブジェクトから Rust のエラーへの変換

libkrun 2 は、VM、ペイロード（カーネル）、各デバイスを、ポインタで指す不透明なオブジェクト（`Handle`）として扱います。失敗しうる関数は最後の引数にエラーオブジェクトの格納先を取り、NULL のハンドルか 0 以外の `KrunResult` で失敗を知らせます。`Outcome` トレイトがこの2通りをまとめ、`checked` が失敗を Rust のエラーに変換します。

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

エラーオブジェクトは、メッセージを C の文字列としては公開していません。代わりに `krun_error_message` がメッセージを分割してコールバック `push` に渡し、`push` がそれを `Vec<u8>` に追記します。

### ファイル名からのバージョン検証

`omvm` は `libkrun` 2.0.0 以降の 2.x を必要とします。しかし、`libkrun` の C API にはバージョン番号を返す関数がありません。ではどうやってバージョンを確認しているのでしょうか。

Unix 系の共有ライブラリは、SONAME（`libkrun.so.2` や `libkrun.2.dylib`）というシンボリックリンクの実体として、`libkrun.so.2.0.0` や `libkrun.2.0.0.dylib` のようにフルバージョンを含んだファイル名でインストールされます。`Context::new` はこれに注目し、最初に `krun_vmm_builder_new` を解決して、そのアドレスを `dl::file`（内部で `dladdr` と `canonicalize` を呼ぶ）に渡して、シンボリックリンク解決後の実ファイル名からバージョンを検査します。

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

この検査は、残りのシンボルを `Krun::load` で読み込む前に行います。1.x しか入っていないなど libkrun 2 がない場合は、その前に SONAME の `dlopen` が失敗し、そのエラーに対応バージョンが入ります。

### `Context` の初期化

`Context::new` は2つのライブラリを読み込み、どの VM にも必要なオブジェクトを作ります。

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

libkrun 2 は渡されたデバイスだけを VM に接続するため、コンソール、エントロピーデバイス、vsock をすべて明示的に追加しています。`krun_vsock_device_new` の第2引数は TSI（Transparent Socket Impersonation）のフラグです。TSI は、ゲスト内のプログラムが作った `AF_INET` ソケットをカーネル内で横取りし、vsock 経由でホスト側のソケットにすり替える仕組みで、ホストの `127.0.0.1` にもアクセスできます。`0` を渡すと、SSH や制御用のソケットには vsock を使いながら、NIC を持たない VM が TSI 経由で IP 通信することを防げます。

その他の主要な設定メソッドも見てみましょう。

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

1. `reclaim_free_memory`：virtio-balloon の Free Page Reporting 機能を有効にします。ゲスト OS 内で大きなファイルを展開したりビルドしたりしてメモリを消費したあと、そのメモリが解放された際、macOS ではこのモード（`REPLACE = 1`）を設定しておかないと、一度書き込まれた物理メモリページがホスト OS に返却されずワーカープロセスの RSS（常駐メモリ量）が膨らんだままになります。
2. `set_root`：起動用ルートを `virtio-fs` で読み取り専用で共有し、その上にオーバーレイを載せます。
   - `krun_fs_overlay_add_file` は、メモリ上のバイト列（`data`）を、マウントのルート直下の仮想的なファイルとして追加します。後述するように、SSH ホスト秘密鍵などを含む起動スクリプト `/omvm-init` を、ホストのディスクに書き込まずにゲストへ渡すために使われます。
   - `krun_init_config_apply` は、libkrun の init とその設定を同じオーバーレイに追加し、カーネルがその init を起動するようにします。設定には、ワークロードとして `/omvm-init` を指定しています。
   - キャッシュ方針 `Always` により、ゲストはファイルを開き直してもデータのキャッシュを使い続けます。起動用ルートは VM の動作中に変わらないため、コマンドのたびに BusyBox を読み直さずに済みます。

`start` は、ペイロードとデバイスを VM に渡して実行に入ります。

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

## 2.4 ワーカーの起動シーケンス（`src/vmm/mod.rs`）

`omvm __worker` が起動されると、`src/vmm/mod.rs` の `worker` 関数から `run` 関数へと処理が進みます。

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

この約60行の関数に、VM の全構成が凝縮されています。処理の順番にも細やかな工夫があります。

1. `omvm __nat` 子プロセスの先行起動：`Context::new()` で `libkrun` を `dlopen` するよりも前に、`nat::launch` で NAT 子プロセス（`omvm __nat`）をスポーンしています。子プロセス側でのポート転送リスナーのバインドや初期化の裏で `libkrun` のロード、コンテキスト設定、ディスクや vsock の登録を並列に進め、最後の `Pending::connect` で準備完了シグナルを待って NIC ソケットを渡しています。
2. ディスクの登録：`Disk::ALL`（`overlay.img` と `storage.img`）を読み書き可能（`Access::ReadWrite`）で、`base.img` を読み取り専用（`Access::ReadOnly`）で登録します。
3. vsock ポートのマッピング：
   - ホストからゲストへ接続する3つのポート（`22` → `ssh.sock`、`6002` → `ctl.sock`、`6003` → `freeze.sock`）は `Client::Host` で登録します。これらは `libkrun` がホスト上に Unix ソケットファイルを作成して待ち受けます。
   - ゲストからホストへ接続する2つのポート（`6001` → ワーカーが作った `agent.sock`、`6004` → ワーカーが作った `action.sock`）は `Client::Guest` で登録します。
4. NIC の追加順序：ゲストの Linux カーネルは、追加された順に `eth0`、`eth1`、`eth2`... とインターフェース名を付けます。まず NAT の NIC を `Pending::connect` で追加して `eth0` とし、続いてプライベートネットワークの NIC を追加します（プライベートネットワーク側は MAC アドレスでインターフェースを識別するため、何番になっても問題ありません）。
5. カーネルパラメータ `cryptomgr.notests=1`：Linux カーネルは起動時に暗号アルゴリズム（AES や SHA など）の自己診断テストを実行しますが、これに毎回約 40 ミリ秒かかります。Kata Containers などの軽量 VM と同様、この自己診断をスキップすることで起動時間を短縮しています。

`worker` は `run` を呼ぶ前に、`SIGTERM` を待つスレッドも起動します（`stop_on_term`）。シグナルを受けると、`omvm stop` と同じ停止要求を `ctl.sock` に送るので、ゲストはページキャッシュを書き戻してから電源を切ります。起動中などでゲストが要求を受け付けなければ、ワーカーはすぐに終了します。macOS では、「アプリのバックグラウンドアクティビティ」でオフのアプリを終了すると、そのアプリの SSH 接続から起動したワーカーに `loginwindow` が `SIGTERM` を送ります。

## 2.5 スクリプトへの変数埋め込みとインメモリ提供（`src/guest.rs`）

ゲストが起動したとき、ゲストの `/omvm-init` は「自分の IP アドレスは何か」「どのラベルのディスクをマウントするか」「SSH のホスト秘密鍵や公開鍵は何か」「どのホストアクションが定義されているか」を知る必要があります。

一般的な VM マネージャー（cloud-init など）では、設定ファイルを入れた ISO イメージや FAT ディスク、あるいは追加の `virtio-fs` マウントを用意してゲストに読ませます。しかし、設定用デバイスを1つ増やしてゲスト内で `mount` コマンドを1回余分に実行するだけでも数ミリ秒のオーバーヘッドが生じます。

`omvm` はデバイスを増やす代わりに、コンパイル時に `include_str!("../guest/omvm-init")` でバイナリに埋め込んだシェルスクリプトの1行目（`#!/bin/sh`）の直後に、シェル変数の代入文（`NAME='VALUE'`）を動的に差し込み、それを先ほどの `krun_fs_overlay_add_file` でメモリ上から `/omvm-init` として提供します。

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

変数を差し込む処理は `src/guest.rs` に実装されています。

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

POSIX シェルにおいて、シングルクォート `'...'` の中では `$` やバッククォート、改行、バックスラッシュを含むあらゆる文字が特殊意味を失い、文字通りに解釈されます。唯一の例外はシングルクォート自身ですが、これは「一度シングルクォートを閉じ（`'`）、エスケープされたシングルクォートを置き（`\'`）、再びシングルクォートを開く（`'`）」という置換 `s.replace('\'', "'\\''")` で完全にエスケープできます。これにより、複数行にわたる SSH 秘密鍵や別のシェルスクリプト本体（`ACTION_CLIENT` や `HOSTS_SCRIPT`）であっても、安全に1つの変数代入文として埋め込むことができます。

さらに `src/guest.rs` の単体テストでは、シェルスクリプト側が参照している大文字の変数（`$NAME` や `${NAME:-}`）をすべて抽出し、Rust 側がセットする `Variable` の集合と過不足なく一致するかを自動検証しています。これにより、スクリプトの変数名を変えたのに Rust 側の定義を直し忘れるといったバグをコンパイル後のテストで即座に検出できます。

## 2.6 macOS の Hypervisor エンタイトルメントとリンカラッパー

Linux では `/dev/kvm` への読み書き権限があればハイパーバイザを利用できますが、macOS で `Hypervisor.framework`（およびそれを使う `libkrun`）を呼び出すには、実行バイナリ自体に `com.apple.security.hypervisor` というエンタイトルメント（権利証明書）を含めてコード署名（`codesign`）を行う必要があります。署名がないバイナリでは、VM の作成が OS に拒否されてエラーになります。

Cargo でビルドしただけでこの署名が自動的に行われるよう、`.cargo/config.toml` と `scripts/link-sign.sh` が連携しています。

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

Cargo の `build.rs`（ビルドスクリプト）はコンパイルの前に実行されるため、最終的な実行ファイルに署名することはできません。そこで、C コンパイラ（リンカ）のラッパースクリプトを `linker` に指定し、`cc` でリンクした直後に生成物（`-o` の引数）へ `codesign --sign -`（アドホック署名）で `macos-entitlements.plist` を付与しています。

また、`Cargo.toml` の `[profile.release]` に `strip = "none"` が指定されていた理由もここにあります。もし `rustc` がリンクの後にシンボル削除（post-link strip）を行うと、せっかく `link-sign.sh` で付与したコード署名のハッシュ値が壊れて無効化されてしまうため、リンカのフラグ（`-Wl,-dead_strip -Wl,-x -Wl,-S`）としてリンクと同時にストリップを行っています。

次章では、`ctx.start()` によってゲストのカーネルが起動したあと、ゲスト内部で `/omvm-init` がどのようにルートファイルシステムを組み立てていくのかを追跡します。
