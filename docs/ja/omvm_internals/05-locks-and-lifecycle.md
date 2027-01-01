# 第5章 ロック設計とプロセスのライフサイクル管理 — `src/lock.rs`, `src/lifecycle/`, `crates/omvm-pin`

[English](../../omvm_internals/05-locks-and-lifecycle.md) | 日本語

第1章で述べたとおり、`omvm` には常駐の管理デーモンがありません。そのため、複数の端末やエディタ（Zed の自動接続など）から同時に `omvm` コマンドが実行されたとき、状態の不整合を防ぎ、どの VM が現在起動中であるかを正確に把握するための「ロック機構」と「プロセス特定機構」がシステムの要となります。

本章では、`src/lock.rs`、`src/lifecycle/`、そして `crates/omvm-pin` を通じて、Unix のファイルロック（`flock`）、型システムによるロック強制、実行中バイナリの保護、そして OS ごとのプロセスハンドルを用いた安全な強制終了の仕組みを解説します。

## 5.1 周辺知識：`flock`、FD 継承、PID 再利用問題

### 1. アドバイザリファイルロック `flock(2)` の性質

Unix 系 OS でプロセス間の排他制御を行う代表的なシステムコールが `flock(2)` です。Rust 1.89 からは標準ライブラリの `std::fs::File` に `lock()`、`lock_shared()`、`try_lock()`、`try_lock_shared()`、`unlock()` として標準搭載されています。

`flock` には以下の重要な性質があります。

- 排他ロック（Exclusive Lock）と共有ロック（Shared Lock）：
  排他ロック（`lock`）は1つのファイルに対して同時に1つのオープンファイル記述（Open File Description）しか保持できません。一方、共有ロック（`lock_shared`）は他に排他ロックを持っている者がいなければ、複数のプロセスが同時に保持できます。
- オープンファイル記述（ファイルテーブルエントリ）に紐づく：
  ロックは「プロセス ID」ではなく、カーネル内の「開かれたファイル（`struct file`）」に紐づきます。したがって、`fork()` や `Command::spawn()` で子プロセスを作ったとき、子プロセスがそのファイルディスクリプタ（FD）を受け継ぐと、親プロセスが終了しても子プロセスが FD を閉じない限りロックは保持され続けます。逆に、プロセスがクラッシュや `SIGKILL` で突然死した場合でも、OS カーネルがすべての FD を自動的に閉じるため、ロックが残留してデッドロックになることはありません。
- `FD_CLOEXEC`（Close-on-Exec）：
  Rust の標準ライブラリ（`File::open` など）が開くすべてのファイルディスクリプタには、自動的に `FD_CLOEXEC` フラグが設定されます。このフラグが付いている FD は、子プロセスが `execve(2)` で新しいプログラムを起動した瞬間にカーネルによって自動的に閉じられます。意図した子プロセス（たとえば `omvm __worker` や `omvm __nat`）にだけロック FD を引き継がせたい場合は、その子プロセスの起動直前にだけ `FD_CLOEXEC` を外す必要があります。

### 2. PID 再利用問題（PID Recycling）と TOCTOU

「起動中のワーカープロセスを強制終了（`omvm stop -f`）したい」という場面を考えましょう。ファイル `<VM>/lease` にワーカーの PID（たとえば `12345`）が書かれているとします。素朴な実装では、このファイルを読み取って `kill(12345, SIGKILL)` を呼びます。

しかし、ここには古典的かつ危険な競合状態（TOCTOU: Time-of-Check to Time-of-Use）があります。

1. `omvm stop -f` が `lease` から PID `12345` を読み取る。
2. その直後、ワーカープロセス `12345` が自発的に終了する。
3. OS カーネルが別の無関係な新しいプロセスに PID `12345` を割り当てる（特に PID の上限が小さい環境や、多数のプロセスが生成・破棄されるビルド中など）。
4. `omvm stop -f` が `kill(12345, SIGKILL)` を実行し、無関係なユーザーのプロセスを殺してしまう。

さらに Linux では、コンテナや `unshare --pid` によって「PID 名前空間（PID Namespace）」が分かれている場合、ワーカーが `lease` に書き込んだ自分の PID と、後から `omvm stop -f` を実行したプロセスから見える `/proc` 上の PID がまったく別のプロセスを指している可能性すらあります。

この問題を根本から解決するには、単なる数値の PID ではなく、「そのプロセス固有の不変なハンドル（参照）」を取得してからロックの保持を再確認し、そのハンドルに対してシグナルを送る必要があります。本章の後半（5.5節）で、`crates/omvm-pin` における Linux と macOS それぞれの解決策を詳しく見ます。

## 5.2 ロックの階層と型による強制（`src/lock.rs`）

`omvm` が使う `flock` ロックは6種類あります。

| ロック対象 | 場所 | 種類 | 保持する主体と目的 |
| --- | --- | --- | --- |
| 状態ロック | `$OMVM_HOME/.locks/.state` | 排他 | CLI。`.base`、`.images`、`.templates` の変更や複製を直列化する |
| ネットワークロック | `$OMVM_HOME/.locks/.networks` | 排他 | CLI。`networks.conf` の更新を直列化する |
| ライフサイクルロック | `$OMVM_HOME/.locks/<VM名>` | 排他 | CLI。特定の VM の作成・起動・停止・設定変更・削除を直列化する（VM ディレクトリの外にあるため削除中も保持できる） |
| VM リース | `$OMVM_HOME/<VM名>/lease` | 排他 | `omvm __worker`。ワーカーが生きている間ずっと保持する。「このロックが取られている＝VM が起動中である」ことを表す |
| NAT リース | `$OMVM_HOME/<VM名>/nat.lease` | 排他 | `omvm __nat`。ポート転送のリスナーを閉じるまで保持する |
| ディレクトリロック | `$OMVM_HOME/<VM名>/`（ディレクトリ自身） | 排他 | `init.sh` を実行中の CLI。プロビジョニング中であることを表す |

ライフサイクルロックは状態ロックやネットワークロックより先に取ります。状態ロックとネットワークロックは同時には取りません。また、複数の VM のライフサイクルロックを同時に取る `delete --all` では、VM 名の辞書順（`vm::list` がソート済みで返す順序）で取得します。ロックの取得順序が一貫しているため、プロセス間でデッドロック（循環待ち）が発生することはありません。

さらに、ロックの取り忘れをコンパイル時に防ぐため、ロックの保持を示す型として `StateGuard`、`LifecycleGuard`（`src/lock.rs`）と `LockedVm`（`src/vm.rs`）を定義しています。

```rust
// src/lock.rs
/// Proof that the state lock is held. Functions that need it take a reference.
pub struct StateGuard {
    _file: File,
}

/// Proof that the lifecycle lock of the VM in `dir` is held.
pub struct LifecycleGuard {
    _file: File,
    dir: PathBuf,
}

/// Serializes disk preparation and directory publication.
pub fn state(state: &Path) -> Result<StateGuard> {
    Ok(StateGuard {
        _file: lock(&state.join(DIR).join(".state"))?,
    })
}

/// Serializes changes to the VM `name`, until the guard is dropped. Use `Vm::lock`.
pub fn lifecycle(state: &Path, name: &str) -> Result<LifecycleGuard> {
    // Kept apart from the VM directory, so the lock outlives deletion and re-creation.
    Ok(LifecycleGuard {
        _file: lock(&state.join(DIR).join(name))?,
        dir: state.join(name),
    })
}
```

```rust
// src/vm.rs
/// A VM whose lifecycle lock is held. Functions that need the lock take a reference.
pub struct LockedVm {
    vm: Vm,
    lock: LifecycleGuard,
}
```

フィールドは非公開（private）なので、いずれもロックを取ることでしか生成できません。そして、`lifecycle::start` や `image::save`、`atomic_dir::publish` といった関数は引数に `&LockedVm` や `&StateGuard` を要求します。`LockedVm` は VM とそのロックを一体にしているため、別の VM のロックを渡すこともできません。`vm` から使われる `Disk::resize` は `&LifecycleGuard` を受け取り、ガードが示すディレクトリのディスクをリサイズします。これにより、ロックを取らずにそれらの関数を呼び出すコードはそもそもコンパイルを通らない設計になっています。

`LockedVm::into_stopped` は、ワーカーが動いていないことを確認して `StoppedVm` を返します。`transfer::export`、`StoppedVm::resize`、`StoppedVm::save` の呼び出しにはこの型が必要です。`lifecycle::start` は `&LockedVm` を受け取るため、`into_locked` で `StoppedVm` を消費するまで VM は停止したままです。ゲストはいつでも電源を切れるので、実行中の VM を表す型はありません。

### 非破壊なロック保持判定（`lock::held`）とブロッキング待機（`lock::wait_free`）

ある VM が現在起動中かどうか（`<VM>/lease` がワーカーによって排他ロックされているか）を調べるにはどうすればよいでしょうか。もし調べる側（プローブ）が `file.try_lock()`（排他ロックの試行）を使ってしまうと、VM が停止していた場合に、ほんの一瞬だけプローブ自身が排他ロックを取ってしまいます。すると、ちょうど同じ瞬間に別のプロセスが `running()` を調べたり `start` しようとしたりしたとき、「プローブが取った排他ロック」を「ワーカーが起動中である」と誤認してしまいます。

そこで `lock::held` は、排他ロックではなく「共有ロック（`try_lock_shared`）」で検査します。

```rust
// src/lock.rs
/// Whether another process holds `file`'s exclusive lock. Probes share their lock,
/// so they never mistake each other for a holder.
pub fn held(file: &File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => file.unlock().map(|()| false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}
```

共有ロック同士は競合しないため、何十個の `omvm list` プロセスが同時に `lock::held` を呼んでもお互いにブロックせず、本物のワーカーが排他ロック（`lock`）を持っているときだけ `WouldBlock`（＝保持されている）が返ります。また、ワーカーを起動する側が排他ロックを取得する `Vm::lease`（`src/vm.rs`）でも、`try_lock()` が `WouldBlock` になった際に `lock::held(&file)?` で再確認し、もし共有ロックのプローブとぶつかっただけなら 1 ミリ秒待ってリトライするようになっています。

また、VM の停止時にワーカーや `omvm __nat` がロックを解放するのを待つ `wait_free` 関数も工夫されています。

```rust
// src/lock.rs
fn wait_free(file: File, timeout: Duration, mut on_tick: impl FnMut()) -> io::Result<bool> {
    const TICK: Duration = Duration::from_millis(100);
    if !held(&file)? {
        return Ok(true);
    }
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().spawn(move || {
        let _ = tx.send(file.lock_shared().and_then(|()| file.unlock()));
    })?;
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        match rx.recv_timeout(TICK.min(remaining)) {
            Ok(result) => return result.map(|()| true),
            Err(mpsc::RecvTimeoutError::Timeout) => on_tick(),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("lock waiter exited without a result"));
            }
        }
    }
}
```

10 ミリ秒間隔などのスリープポーリングでロック解放を待つと、ワーカーが終了してから次のポーリング周期まで平均 5 ミリ秒、最大 10 ミリ秒の無駄な待ち時間が発生します。そこで、別スレッドでブロッキングの `file.lock_shared()` を呼ばせ、カーネルがワーカーの終了と同時にロックを解放した瞬間にチャネル `rx` で起床するようにしています。これにより、ポーリングのタイムラグなしで即座に停止処理が完了し、かつメインスレッド側は 100 ミリ秒ごとに `on_tick()`（コンソールログの進捗出力）を実行し、タイムアウトも管理できます。

## 5.3 実行バイナリのピン留め（`src/lifecycle/binary.rs`）

開発中に `cargo install` や `brew upgrade` でホストの `omvm` バイナリを新しいバージョンに更新したとき、すでに起動中の VM があるとどうなるでしょうか。

起動中のワーカープロセスは、ゲストからホストアクションが呼ばれるたびに自分自身のバイナリ（`std::env::current_exe()`）を `omvm __action_monitor` としてスポーンします。もしインストール先のバイナリが削除・置換されていたり、引数の仕様が変わっていたりすると、起動中の VM のホストアクションが動かなくなってしまいます。また、仮に VM ディレクトリごとに `<VM>/omvm` というハードリンクを作ると、macOS では「新しく作られたパスの実行ファイルを初めて `exec` するとき」に Gatekeeper / AppleMobileFileIntegrity による署名検証が走り、毎回約 20 ミリ秒の遅延が発生してしまいます。

`src/lifecycle/binary.rs` は、この2つの問題を同時に解決しています。

```rust
// src/lifecycle/binary.rs
fn current_binary_key() -> Result<(PathBuf, String)> {
    use std::os::unix::fs::MetadataExt;
    let installed = std::env::current_exe()?.canonicalize()?;
    let meta = fs::metadata(&installed)?;
    let key = format!("{}-{}-{}", meta.dev(), meta.ino(), meta.mtime());
    Ok((installed, key))
}
```

1. 現在の `omvm` バイナリの「デバイス番号・inode 番号・更新時刻（`<dev>-<ino>-<mtime>`）」をキーとして、`$OMVM_HOME/.bin/<key>/omvm` にハードリンク（別ファイルシステムならコピー）を作ります。同じビルドの `omvm` バイナリを使う限り、すべての VM がこの1つのパスを共有するため、macOS の初回 `exec` キャッシュが常に温まった状態（0 ミリ秒）に保たれます。
2. 起動したワーカーは、自分の `.bin/<key>/omvm` ファイルを開いて「共有ロック（`lock_shared`）」をプロセス終了まで保持し続けます（`src/vmm/mod.rs` の `_binary_pin`）。
3. `start` や `delete` の際に呼ばれる `sweep_bin_dir` は、現在のビルド以外の `.bin/<key>/omvm` に対して排他ロック（`try_lock`）を試みます。もし1台でもその古いバイナリで動いているワーカーがいれば共有ロックと競合して失敗するため残され、全ワーカーが終了していれば排他ロックが成功して古いディレクトリが自動削除（ガベージコレクション）されます。

## 5.4 ワーカーの起動、SSH プローブ、プロビジョニングロックのハンドオフ（`src/lifecycle/mod.rs`）

`lifecycle::launch` から `lifecycle::start` の流れを見てみましょう。

```rust
// src/lifecycle/mod.rs
fn launch(vm: &Vm, lease: WorkerLease, rescue: bool, config_dir: &Path) -> Result<(Child, File)> {
    if !rescue && vm.config()?.ssh_agent {
        ssh::require_agent_keys()?;
    }
    // Remove sockets left by the previous boot before starting the worker.
    for socket in vm.sockets() {
        file::remove_if_exists(&socket)?;
    }
    // The worker's binary before `<state>/.bin/` (see link_executable).
    file::remove_if_exists(&vm.dir().join("omvm"))?;
    if rescue {
        File::create(vm.rescue())?;
    } else {
        file::remove_if_exists(&vm.rescue())?;
    }
    ssh::write_config(vm, vm.dir(), config_dir)?;
    let fd = lease.into_worker_fd()?;
    let log_file = File::create(vm.console_log())?;
    let (executable, binary) = binary::link_executable(vm)?;
    let mut worker = vmm::command(&executable, "__worker", vm.dir());
    worker
        .arg(fd.as_raw_fd().to_string())
        .arg(config_dir)
        .stdin(Stdio::null())
        .stdout(log_file.try_clone()?)
        .stderr(log_file);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        worker.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Unrelated commands cannot inherit the lease.
    sys::inherit_fd(&mut worker, fd);
    Ok((worker.spawn()?, binary))
}
```

ここで `lease.into_worker_fd()` は、CLI が排他ロックを取得した `<VM>/lease` ファイルのサイズを 0 に切り詰め（前回のワーカーの PID を消去し）、所有権を持つ `OwnedFd` として返します。そして `sys::inherit_fd(&mut worker, fd)`（`pre_exec` 内で `fcntl(fd, F_SETFD, 0)` を呼んで `FD_CLOEXEC` を外す）によって、ワーカープロセスにこのオープンファイル記述を引き継がせます。`fd` は `worker` コマンドが所有するため、親側は `launch` を抜けると閉じられます。

同時に `pre_exec` で `libc::setsid()` を呼ぶことで、ワーカープロセスを新しいセッションのリーダーにし、起動元の制御端末（TTY）から完全に切り離します。これにより、ユーザーが端末で Ctrl-C を押したりターミナルウィンドウを閉じたりしても、バックグラウンドの VM が勝手に終了することはありません。

ワーカーが起動したら、ホストは `wait_for_ssh` で `<VM>/ssh.sock` から OpenSSH のグリーティングバナー（`"SSH-"`）が届くのを待ちます。

```rust
// src/lifecycle/mod.rs
#[derive(Default)]
struct Probe {
    stream: Option<UnixStream>,
    matched: usize,
}

impl Probe {
    fn greeted<const N: usize>(
        &mut self,
        socket: &Path,
        greeting: &[u8; N],
        timeout: Duration,
    ) -> bool {
        use io::ErrorKind::{TimedOut, WouldBlock};
        if self.stream.is_none() {
            self.stream = UnixStream::connect(socket).ok();
            self.matched = 0;
        }
        let Some(mut stream) = self.stream.as_ref() else {
            return false;
        };
        let remaining = &greeting[self.matched..];
        let mut buf = [0; N];
        let read = sys::set_read_timeout(stream, timeout)
            .and_then(|()| stream.read(&mut buf[..remaining.len()]));
        match read {
            Ok(n) if n > 0 && remaining.starts_with(&buf[..n]) => {
                self.matched += n;
                return self.matched == N;
            }
            Err(e) if matches!(e.kind(), WouldBlock | TimedOut) => {}
            _ => self.stream = None,
        }
        false
    }
}
```

この `Probe` の特徴は、「タイムアウト（200 ミリ秒）が来ても接続が閉じていなければ `self.stream` を閉じずにそのまま維持し、次のループで続きの読み取りを行う」という点です。第3章で見たとおり、ゲスト側の `socat` リレーは接続1本ごとにプロセスを fork して `sshd` への接続を 1 ミリ秒間隔でリトライします。もしホスト側が 200 ミリ秒ごとに接続を切って繋ぎ直してしまうと、ゲスト内にリトライ中の `socat` プロセスが何個も溜まって vCPU を奪い合ってしまいます。1本の接続を開いたまま待つことで、ゲスト内のリレーも1つだけに保たれます。

### プロビジョニングロックへのハンドオフ（`start_and_claim`）

SSH が応答するようになったあと、初回起動の VM では `~/.config/omvm/init.sh` を実行します。`init.sh` の中では `apt-get install` などが走るため、完了までに数十秒かかることがあります。もしその間ずっとライフサイクルロック（`.locks/<VM名>`）を保持し続けてしまうと、別の端末でユーザーが `omvm ssh NAME` で様子を見に行ったり、`omvm stop NAME -f` で中断したりしようとしても、ロック待ちでブロックされてしまいます。

そこで `start_and_claim` は、ライフサイクルロックを保持したまま「VM ディレクトリ自身（`<OMVM_HOME>/<VM名>`）に対する排他ロック」を取得し、直後にライフサイクルロックを解放（ハンドオフ）します。これにより、`init.sh` の実行中であっても通常の SSH 接続や強制停止・強制削除は妨げられず、一方で通常の `omvm stop`（`-f` なし）や `omvm image create` は `vm.provisioning()`（ディレクトリロックの保持確認）を見て「`init.sh is running`」と安全に拒否できます。

## 5.5 プロセスのピン留めと安全な強制停止（`crates/omvm-pin`）

最後に、5.1節で触れた「PID 再利用問題」と「PID 名前空間の不一致」を解決する `lifecycle::kill` と独立クレート `crates/omvm-pin` の実装を見てみましょう。

```rust
// src/lifecycle/mod.rs
/// Stops the worker without waiting for the guest.
pub fn kill(vm: &LockedVm) -> Result<()> {
    // Pin, then check the lease, as docs/omvm_internals/05-locks-and-lifecycle.md explains.
    let worker = omvm_pin::Process::pin(vm.worker_pid()?, &vm.lease_path());
    if vm.running()? {
        worker?.kill()?;
    }
    let held = "VM worker did not release its disks after forced stop";
    lock::wait_released(&vm.lease_path(), KILL_TIMEOUT, held, || ())?;
    vmm::wait_for_nat(vm.dir())
}
```

この3行の順序が極めて重要です。

1. まず `lease` ファイルの1行目から `pid` を読み、OS 固有の `omvm_pin::Process::pin(pid, &vm.lease_path())` でそのプロセスの不変ハンドル `worker` を取得（ピン留め）します。
2. 次に `if vm.running()?` で、`lease` の排他ロックが「今この瞬間も保持されていること」を確かめます。
3. もしステップ 2 で `lease` がまだ保持されているなら（かつ`LockedVm` がライフサイクルロックを保持しているため新しいワーカーが起動した可能性もないなら）、ステップ 1 の時点でそのワーカーは確実に生存していたことになります。したがって、ステップ 1 で取得したハンドル `worker` は間違いなくそのワーカープロセスを指しています。仮にステップ 2 とステップ 3（`worker?.kill()?`）の間の極小の隙間にワーカーが終了して PID が別プロセスに再利用されたとしても、ハンドル `worker` は古いプロセスインスタンスに束縛されているため、新しいプロセスにはシグナルが届きません。

では、`crates/omvm-pin` において Linux と macOS それぞれでどのようにプロセスをピン留めしているのかを見てみましょう。

### Linux の実装：`/proc/<pid>` ディレクトリ FD と `pidfd_send_signal`

```rust
// crates/omvm-pin/src/linux.rs
/// A procfs process directory, which keeps referring to the same process.
pub struct Process(File);

impl Process {
    /// Fails unless the process is the worker holding `lease`: this /proc may number
    /// PIDs in another namespace than the worker's.
    pub fn pin(pid: libc::pid_t, lease: &Path) -> io::Result<Self> {
        let dir = File::open(format!("/proc/{pid}"))?;
        // Read through the pinned directory, so a reused PID cannot redirect it.
        let pinned = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let lease = fs::metadata(lease)?;
        let not_worker =
            || io::Error::other(format!("process {pid} in /proc is not the VM's worker"));
        let fd = lease_fd(&fs::read(format!("{pinned}/cmdline"))?).ok_or_else(not_worker)?;
        // A worker keeps its lease descriptor open for life, so one stat identifies it.
        let held = match fs::metadata(format!("{pinned}/fd/{fd}")) {
            Ok(held) => held,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(not_worker()),
            Err(e) => {
                let context = format!("cannot inspect descriptor {fd} of process {pid}: {e}");
                return Err(io::Error::new(e.kind(), context));
            }
        };
        if (held.dev(), held.ino()) != (lease.dev(), lease.ino()) {
            return Err(not_worker());
        }
        Ok(Self(dir))
    }

    pub fn kill(&self) -> io::Result<()> {
        // SAFETY: pidfd_send_signal accepts a procfs process directory descriptor.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        let e = io::Error::last_os_error();
        if rc < 0 && e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
        Ok(())
    }
}
```

Linux カーネルでは、`/proc/<pid>` ディレクトリを `open` して得たファイルディスクリプタは、カーネル内部のプロセス構造体（`struct pid`）への直接の参照として機能し、そのまま `pidfd_send_signal(2)` システムコールに渡すことができます。もしプロセスが終了して同じ PID 番号が別プロセスに再利用されても、すでに開かれている `dir` ディスクリプタは終了した元のプロセスを指し続け、`pidfd_send_signal` は安全に `ESRCH`（プロセスが存在しない）を返します。

さらに Linux では `/proc` がワーカーとは別の PID 名前空間をマウントしているケースに備え、開いたディレクトリ FD（`/proc/self/fd/<dir_fd>`）を経由して以下の2点を検証しています。

1. `cmdline` が `<exe> __worker <VM_DIR> <LEASE_FD> <CONFIG_DIR>` の形式であること。
2. そのプロセスのファイルディスクリプタ `<LEASE_FD>`（`/proc/self/fd/<dir_fd>/fd/<LEASE_FD>`）の `stat`（デバイス番号 `dev()` と inode 番号 `ino()`）が、ホスト上の `<VM>/lease` ファイルと完全に一致すること。

これにより、たとえ別名前空間で偶然同じ PID を持つプロセスが存在していても、誤ってシグナルを送ることは絶対にありません。

### macOS の実装：`proc_pidinfo`（世代番号 `pid_version`）と `audit_token_t`

macOS には `/proc` がありませんが、XNU カーネルはプロセスが作られるたびにインクリメントされる世代番号（`pid_version`）を管理しています。

```rust
// crates/omvm-pin/src/macos.rs
const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

/// struct proc_uniqidentifierinfo in XNU's sys/proc_info.h.
#[repr(C)]
struct Identity {
    uuid: [u8; 16],
    unique_id: u64,
    parent_unique_id: u64,
    pid_version: i32,
    reserved: [u32; 5],
}

unsafe extern "C" {
    /// libproc.h, macOS 14.2 and later.
    fn proc_signal_with_audittoken(token: *mut [u32; 8], sig: libc::c_int) -> libc::c_int;
}

pub struct Process {
    pid: libc::pid_t,
    version: i32,
}

impl Process {
    /// macOS has no PID namespaces, so a held lease identifies the worker (see lifecycle::kill).
    pub fn pin(pid: libc::pid_t, _lease: &std::path::Path) -> io::Result<Self> {
        let mut identity = MaybeUninit::<Identity>::uninit();
        let size = size_of::<Identity>() as libc::c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDUNIQIDENTIFIERINFO,
                0,
                identity.as_mut_ptr().cast(),
                size,
            )
        };
        if read != size {
            return Err(io::Error::last_os_error());
        }
        let version = unsafe { identity.assume_init() }.pid_version;
        Ok(Self { pid, version })
    }

    pub fn kill(&self) -> io::Result<()> {
        // audit_token_t holds the PID at 5 and its generation at 7.
        let mut token = [0; 8];
        token[5] = self.pid as u32;
        token[7] = self.version as u32;
        // SAFETY: token is a valid audit_token_t.
        let rc = unsafe { proc_signal_with_audittoken(&mut token, libc::SIGKILL) };
        if rc != 0 && rc != libc::ESRCH {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(())
    }
}
```

`proc_pidinfo` に `PROC_PIDUNIQIDENTIFIERINFO`（17）を渡してその時点の `pid_version` を取得し、シグナル送信時には `audit_token_t`（8個の `u32` 配列のうちインデックス 5 が PID、インデックス 7 が `pid_version`）を組み立てて `proc_signal_with_audittoken` を呼び出します。カーネル側で現在のプロセスの `pid_version` と一致するかを検査してからシグナルを配送するため、PID が再利用されていても別のプロセスに届くことはありません。
