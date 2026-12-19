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

ここで `dlclose` を呼ぶ Drop 実装がないのは意図的な設計です。コメントにあるとおり、`libkrun` は初期化や起動の途中でエラーを返した場合でも内部でワーカースレッドを走らせ続けている可能性があり、そこで `dlclose` によってコード領域をアンマップするとセグメンテーション違反（SIGSEGV）を引き起こす恐れがあるためです。ワーカープロセスは VM ごとに独立したプロセスであり、エラーが起きればプロセス自体が終了するため、ハンドルを閉じる必要はありません。

また、`symbol` 関数では `*mut c_void`（生ポインタ）をジェネリックな関数ポインタ型 `F`（たとえば `unsafe extern "C" fn(u32) -> i32`）に変換するために `std::mem::transmute_copy` を使っています。Rust ではジェネリック型 `F` に対する直接の `transmute` はサイズ検査の制約でコンパイルできないため、`F: Copy` を制約とした上でポインタのビット表現をコピーしています。

## 2.3 `libkrun` のラッパーとバージョン検証（`crates/omvm-libkrun/src/lib.rs`）

続いて、`dl.rs` を使って `libkrun` の関数群を読み込む `crates/omvm-libkrun/src/lib.rs` を見ていきます。

### 宣言的マクロによる API テーブルの生成

10個以上の C 関数に対して手書きで構造体定義と `dl::symbol` の呼び出しを書くと、関数名のタイプミスやシグネチャの不一致が起きやすくなります。そこで `api!` マクロを使って、C ヘッダに対応する宣言から構造体 `Api` とロード関数を一括生成しています。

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

`concat!(stringify!($name), "\0")` によって、コンパイル時に末尾に NUL バイトを付与した文字列リテラルが作られるため、実行時に `CString` をヒープ確保する必要すらありません。

### ファイル名からのバージョン検証

`omvm` は `libkrun` 1.19.8 以降の 1.x 系に依存しています（1.19.8 で追加された機能やバグ修正が必要なため）。しかし、`libkrun` の C API にはバージョン番号を返す関数がありません。ではどうやってバージョンを確認しているのでしょうか。

Unix 系の共有ライブラリは、SONAME（`libkrun.so.1` や `libkrun.1.dylib`）というシンボリックリンクの実体として、`libkrun.so.1.19.8` や `libkrun.1.19.8.dylib` のようにフルバージョンを含んだファイル名でインストールされます。`Context::new` はこれに注目し、まずどのバージョンにも存在する `krun_create_ctx` のアドレスを取得し、`dl::file`（内部で `dladdr` と `canonicalize` を呼ぶ）によってシンボリックリンク解決後の実ファイル名を取得してバージョンを検査します。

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

この検査を `Api::load(handle)` の前に行うことで、古い `libkrun` が入っていた場合に「謎のシンボルが見つからない」という不親切なエラーではなく、「`libkrun.so.1.18.0 is not supported; install libkrun 1.19.8 or a later 1.x`」という的確なエラーメッセージを出力できます。

### `Context` の初期化と `libkrun` 特有の挙動の制御

`Context::new` から始まる一連のメソッドには、`libkrun` の内部仕様を熟知した上での重要な設定が並んでいます。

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

ここで `krun_disable_implicit_vsock` を呼んでから `krun_add_vsock(id, 0)` を呼んでいるのには理由があります。`libkrun` には TSI（Transparent Socket Impersonation）という機能があります。これはゲスト内のプログラムが通常の `AF_INET`（TCP/UDP）ソケットを作ったとき、カーネル内でそれを横取りして vsock 経由でホスト側のソケットシステムコールにすり替える仕組みです。

既定の vsock デバイスをそのまま使うと、ユーザーが `omvm create --no-nat` で外部ネットワークを遮断したつもりでも、virtio-net の NIC がないことを検知した `libkrun` が自動で TSI を有効にし、ゲストからホストのネットワークへ抜け道ができてしまいます。さらにホストの `127.0.0.1` にもアクセスできてしまいます。そのため、暗黙の vsock を無効化し、TSI フラグを `0`（無効）にした純粋な vsock デバイスを明示的に追加しています。

その他の主要な設定メソッドも見てみましょう。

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

1. `reclaim_free_memory`：virtio-balloon の Free Page Reporting 機能を有効にします。ゲスト OS 内で大きなファイルを展開したりビルドしたりしてメモリを消費したあと、そのメモリが解放された際、macOS ではこのモード（`REPLACE = 1`）を設定しておかないと、一度書き込まれた物理メモリページがホスト OS に返却されずワーカープロセスの RSS（常駐メモリ量）が膨らんだままになります。
2. `add_file`（`krun_fs_add_overlay_file`）：ホストのディレクトリを共有する `virtio-fs` のルート直下に、ホストのディスクには書き込まずメモリ上のバイト列（`data`）を仮想的なファイルとして載せる機能です。後述するように、SSH ホスト秘密鍵などを含む起動スクリプト `/omvm-init` をメモリから直接ゲストへ渡すために使われます。
3. `set_init`（`krun_set_exec`）：ゲストで最初に起動するプログラム（`/omvm-init`）を指定します。ここで第4引数 `envp` に NULL ポインタを渡してしまうと、`libkrun` は「環境変数が指定されなかったので、ホストプロセスの環境変数（`environ`）をすべてゲストに引き継ぐ」という動作をします。そうなると、ホストのシェルに設定されていた API キーやトークンがゲストのカーネルコマンドライン（`/proc/cmdline`、ゲスト内の全ユーザーが読める）に露出してしまいます。それを防ぐため、明示的に空（カーネルパラメータのみ）の配列 `envp` を渡しています。なお、`libkrun` の実装が最初の NULL 要素でループを止めずに固定長 `MAX_ARGS`（4096要素）まで配列を読み取るため、バッファオーバーランが起きないよう `[ptr::null(); 4096]` の固定長配列を用意しています。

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

この約60行の関数に、VM の全構成が凝縮されています。処理の順番にも細やかな工夫があります。

1. `omvm __nat` 子プロセスの先行起動：`Context::new()` で `libkrun` を `dlopen` するよりも前に、`nat::launch` で NAT 子プロセス（`omvm __nat`）をスポーンしています。子プロセス側でのポート転送リスナーのバインドや初期化の裏で `libkrun` のロード、コンテキスト設定、ディスクや vsock の登録を並列に進め、最後の `Pending::connect` で準備完了シグナルを待って NIC ソケットを渡しています。
2. ディスクの登録：`Disk::ALL`（`overlay.img` と `storage.img`）を読み書き可能（`read_only = false`）で、`base.img` を読み取り専用（`read_only = true`）で登録します。
3. vsock ポートのマッピング：
   - ホストからゲストへ接続する3つのポート（`22` → `ssh.sock`、`6002` → `ctl.sock`、`6003` → `freeze.sock`）は `listen = true` で登録します。これらは `libkrun` がホスト上に Unix ソケットファイルを作成して待ち受けます。
   - ゲストからホストへ接続する2つのポート（`6001` → ホストの `SSH_AUTH_SOCK`、`6004` → ワーカーが作った `action.sock`）は `listen = false` で登録します。
4. NIC の追加順序：ゲストの Linux カーネルは、追加された順に `eth0`、`eth1`、`eth2`... とインターフェース名を付けます。まず NAT の NIC を `Pending::connect` で追加して `eth0` とし、続いてプライベートネットワークの NIC を追加します（プライベートネットワーク側は MAC アドレスでインターフェースを識別するため、何番になっても問題ありません）。
5. カーネルパラメータ `cryptomgr.notests=1`：Linux カーネルは起動時に暗号アルゴリズム（AES や SHA など）の自己診断テストを実行しますが、これに毎回約 40 ミリ秒かかります。Kata Containers などの軽量 VM と同様、この自己診断をスキップすることで起動時間を短縮しています。

## 2.5 スクリプトへの変数埋め込みとインメモリ提供（`src/guest.rs`）

ゲストが起動したとき、ゲストの `/omvm-init` は「自分の IP アドレスは何か」「どのラベルのディスクをマウントするか」「SSH のホスト秘密鍵や公開鍵は何か」「どのホストアクションが定義されているか」を知る必要があります。

一般的な VM マネージャー（cloud-init など）では、設定ファイルを入れた ISO イメージや FAT ディスク、あるいは追加の `virtio-fs` マウントを用意してゲストに読ませます。しかし、設定用デバイスを1つ増やしてゲスト内で `mount` コマンドを1回余分に実行するだけでも数ミリ秒のオーバーヘッドが生じます。

`omvm` はデバイスを増やす代わりに、コンパイル時に `include_str!("../guest/omvm-init")` でバイナリに埋め込んだシェルスクリプトの1行目（`#!/bin/sh`）の直後に、シェル変数の代入文（`NAME='VALUE'`）を動的に差し込み、それを先ほどの `krun_fs_add_overlay_file` でメモリ上から `/omvm-init` として提供します。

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

変数を差し込む処理は `src/guest.rs` に実装されています。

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

POSIX シェルにおいて、シングルクォート `'...'` の中では `$` やバッククォート、改行、バックスラッシュを含むあらゆる文字が特殊意味を失い、文字通りに解釈されます。唯一の例外はシングルクォート自身ですが、これは「一度シングルクォートを閉じ（`'`）、エスケープされたシングルクォートを置き（`\'`）、再びシングルクォートを開く（`'`）」という置換 `s.replace('\'', "'\\''")` で完全にエスケープできます。これにより、複数行にわたる SSH 秘密鍵や別のシェルスクリプト本体（`ACTION_CLIENT` や `HOSTS_SCRIPT`）であっても、安全に1つの変数代入文として埋め込むことができます。

さらに `src/guest.rs` の単体テストでは、シェルスクリプト側が参照している大文字の変数（`$NAME` や `${NAME:-}`）をすべて抽出し、Rust 側がセットする `Variable` の集合と過不足なく一致するかを自動検証しています。これにより、スクリプトの変数名を変えたのに Rust 側の定義を直し忘れるといったバグをコンパイル後のテストで即座に検出できます。

## 2.6 macOS の Hypervisor エンタイトルメントとリンカラッパー

Linux では `/dev/kvm` への読み書き権限があればハイパーバイザを利用できますが、macOS で `Hypervisor.framework`（およびそれを使う `libkrun`）を呼び出すには、実行バイナリ自体に `com.apple.security.hypervisor` というエンタイトルメント（権利証明書）を含めてコード署名（`codesign`）を行う必要があります。署名がないバイナリで `krun_start_enter` を呼ぶと、OS に拒否されてエラーになります。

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
