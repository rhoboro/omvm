# 第1章 全体像とアーキテクチャ — デーモンを持たない VM マネージャーの設計

[English](../../omvm_internals/01-architecture.md) | 日本語

本章では、One More VM（`omvm`）が解決しようとしている課題、その基盤となる仮想化技術の基礎知識、そして常駐デーモンを持たずに複数の仮想マシン（VM）を管理する全体アーキテクチャを解説します。

## 1.1 `omvm` が目指す開発環境

ソフトウェア開発において、AI エージェントが自律的にコードベースを探索し、パッケージを導入し、ビルドやテストを実行する場面が増えています。AI エージェントが本来の能力を発揮するには、`sudo` や `apt`、Docker などを自由に使える環境が必要です。一方で、開発者のホストマシン上でエージェントに直接その自由を与えると、意図しない設定変更や、強い権限を持つ認証情報（たとえば GitHub CLI の `gh` トークンやホストのプライベートファイル）へのアクセスといったリスクが生じます。

`omvm` は、このトレードオフを解消するために作られたローカル開発用の小さな VM マネージャーです。以下の特徴を備えています。

1. ハードウェア仮想化による強力な隔離：ゲスト OS（Ubuntu）内で `root` 権限を自由に使い、パッケージを入れたり Docker を動かしたりしても、ホスト環境は汚れません。
2. 必要な権限だけの選択的な橋渡し：ホストの SSH エージェント（`SSH_AUTH_SOCK`）を転送して Git のコミット署名や `git push` を許可したり、「ホストアクション」によってホスト側で許可したスクリプト（特定のオプションに絞った `gh pr create` など）だけをゲストから呼び出したりできます。
3. 普段使いに耐える速度：イメージの保存・復元や Copy-on-Write クローン、徹底したブートパスの最適化により、VM の作成や起動は1秒もかからずに完了します（数値は [performance.md](../performance.md) を参照）。エディタ（Zed など）から SSH 接続した瞬間に停止中の VM を自動起動しても、違和感のある待ち時間は発生しません。
4. 最小限の複雑さと外部依存の排除：Ubuntu 以外のディストリビューション対応やホストディレクトリのマウント、常駐の管理デーモンといった機能はあえて実装せず、外部のネットワークプロキシ（`gvproxy` や `passt` など）すら使わずに、単一のバイナリと数本のシェルスクリプトだけで動作します。

その構成はルートの `Cargo.toml` にも表れています。

```toml
# Cargo.toml
[package]
name = "omvm"
version = "0.8.0"
edition.workspace = true
rust-version.workspace = true
publish.workspace = true
license.workspace = true
repository = "https://github.com/rhoboro/omvm"
description = "A small VM manager for local development"

[workspace]
members = [
    "crates/omvm-sansio-action",
    "crates/omvm-libkrun",
    "crates/omvm-sansio-model",
    "crates/omvm-nat",
    "crates/omvm-sansio-netstack",
    "crates/omvm-pin",
]

[workspace.package]
edition = "2024"
rust-version = "1.89"
publish = false
license = "MIT"

[workspace.dependencies]
libc = "=0.2.177"

[dependencies]
libc.workspace = true
omvm-sansio-action = { path = "crates/omvm-sansio-action" }
omvm-libkrun = { path = "crates/omvm-libkrun" }
omvm-sansio-model = { path = "crates/omvm-sansio-model" }
omvm-nat = { path = "crates/omvm-nat" }
omvm-sansio-netstack = { path = "crates/omvm-sansio-netstack" }
omvm-pin = { path = "crates/omvm-pin" }
```

プロジェクトはルートパッケージ `omvm` と、役割ごとに切り出された6つの内部クレート（`omvm-sansio-action`、`omvm-libkrun`、`omvm-sansio-model`、`omvm-nat`、`omvm-pin`、`omvm-sansio-netstack`）からなる Cargo ワークスペースで構成されています。そしてワークスペース全体を通じて、外部クレートへの依存は OS のシステムコールや C ライブラリの型定義を提供する `libc` ただ1つです。コマンドライン引数のパース、設定ファイルの読み書き、並列処理、ソケット通信、ファイルロック、さらにはユーザー空間の IPv4 TCP/UDP/ICMP/DNS NAT スタックにいたるまで、すべて Rust の標準ライブラリと `libc` のみで実装されています。

## 1.2 周辺知識：仮想化と VMM の基礎

`omvm` のコードを読み解くために、まず現代の仮想化スタックにおける役割分担を整理しておきましょう。

```mermaid
graph TD
    subgraph Host["ホスト OS (Linux / macOS)"]
        CLI["omvm CLI / OpenSSH"]
        Worker["omvm __worker プロセス"]
        NatWorker["omvm __nat 子プロセス<br/>(crates/omvm-nat)"]
        subgraph VMM["libkrun (crates/omvm-libkrun)"]
            Virtio["virtio デバイスエミュレーション<br/>(blk / fs / net / vsock)"]
            Kernel["libkrunfw (ゲスト Linux カーネル)"]
        end
        Hypervisor["ハイパーバイザ<br/>(Linux: KVM / macOS: Hypervisor.framework)"]
    end

    CLI <-->|Unix ソケット| Worker
    NatWorker <-->|Unix データグラムソケットペア| VMM
    Worker --> VMM
    VMM <--> Hypervisor
```

### ハイパーバイザと VMM（Virtual Machine Monitor）

仮想マシンを動かすには、大きく分けて「ハイパーバイザ」と「VMM（仮想マシンモニタ）」の2つの層が関わります。

1. ハイパーバイザ（KVM / Hypervisor.framework）：
   ホスト OS のカーネルが提供する機能です。CPU の仮想化支援機能（Intel VT-x / AMD-V や Arm の EL2）を操作し、ゲスト用の仮想 CPU（vCPU）の実行とゲスト物理メモリのマッピングを管理します。Linux では `/dev/kvm` を通じて操作する KVM（Kernel-based Virtual Machine）、macOS では `Hypervisor.framework` がこれに該当します。ハイパーバイザ自身はディスクやネットワークカードといった周辺機器を知りません。
2. VMM（QEMU、Firecracker、libkrun など）：
   通常のユーザー空間プロセスとして動作し、ハイパーバイザの API を呼び出して VM のメモリ領域を確保し、vCPU スレッドを走らせます。ゲストが I/O 操作を行おうとして処理がハイパーバイザから VMM に戻ってきたとき（VM Exit）、ディスクの読み書きやネットワークパケットの送受信をエミュレートするのが VMM の仕事です。

### `libkrun` と `libkrunfw`

`omvm` は VMM 部分をゼロから書くのではなく、`libkrun` という共有ライブラリ（C 言語の API を持つ Rust 製ライブラリ）を利用しています。

- `libkrun`：プロセス内に組み込める軽量な VMM ライブラリです。`krun_vmm_run_and_exit` という関数を呼ぶと、呼び出したプロセス自身がそのまま VM を実行する VMM プロセスになります。
- `libkrunfw`：ゲスト用の Linux カーネルを共有ライブラリ（`libkrunfw.so.6` または `libkrunfw.6.dylib`）としてパッケージングしたものです。通常のブートローダ（GRUB や UEFI）を経由せず、`libkrun` がメモリ上にカーネルイメージを直接展開して即座にエントリポイントへジャンプするため、数十ミリ秒でカーネルが立ち上がります。

### `virtio` デバイスと `vsock`

昔の仮想化ソフトは、実在する古いハードウェア（Intel e1000 ネットワークカードや IDE コントローラなど）のレジスタ操作をソフトウェアで忠実に模倣していました。しかし、その模倣は複雑でオーバーヘッドが大きいため、現在は「ゲスト OS 自身が仮想環境で動いていることを認識し、VMM と効率よくデータを受け渡す」ための共通規格である `virtio`（準仮想化デバイス規格）が標準となっています。

`omvm` は `libkrun` を通じて以下の4種類の `virtio` デバイスを使用します。

- `virtio-fs`：ホスト上のディレクトリを、ディスクイメージ化することなくゲストに直接マウントさせる仕組みです。`omvm` ではゲストが最初に起動する小さなルート（`<VM>/root/`）の共有にのみ使います。
- `virtio-blk`：ホスト上のファイル（`base.img`、`overlay.img`、`storage.img`）を、ゲストからブロックデバイス（`/dev/vda` などのディスク）として見せる仕組みです。
- `virtio-net`：ゲストにイーサネットのネットワークインターフェース（`eth0` など）を提供します。`libkrun` はゲストが送出したイーサネットフレームを、ホストの Unix データグラムソケットへ1フレームずつそのまま流します。
- `virtio-vsock`（`AF_VSOCK`）：ホストとゲストの間で直接ストリーム通信を行うためのソケットです。TCP/IP スタックや IP アドレス、ルーティングテーブルを一切経由せず、「CID（Context ID、ホストは常に `2`）」と「ポート番号」だけで通信できます。`libkrun` はゲストの vsock ポートをホスト上の Unix ドメインソケット（`ssh.sock` や `ctl.sock` など）に変換します。

SSH 接続や停止要求に TCP/IP ではなく `vsock` を使うことで、VM ごとにホストの空きポートを探して割り当てる必要がなくなり、NAT（外部ネットワーク）を無効にした VM に対してもまったく同じ方法で SSH ログインや制御が行えます。

## 1.3 単一バイナリによるマルチプロセス構成

多くの仮想化ツールやコンテナランタイムは、バックグラウンドで常駐する管理デーモン（たとえば `dockerd`）を持ち、CLI はデーモンに API リクエストを送る設計を採ります。しかし、管理デーモンがあると「デーモン自身の起動・停止・クラッシュ時の復旧」「デーモンと CLI のバージョン不一致」「デーモンが全 VM の状態をメモリ上に抱えることによる複雑化」といった問題が生まれます。

`omvm` には常駐の管理デーモンが存在しません。代わりに、ディスク上の状態ディレクトリ（`$OMVM_HOME`）と OS のファイルロック（`flock`）を信頼できる唯一の情報源とし、`omvm` バイナリ自身が引数によって8つの異なる役割（ロール）を演じ分けます。

`src/main.rs` の `run` 関数を見ると、通常のユーザー向けコマンド（`create`、`start`、`ssh` など）の前に、`__` で始まる内部コマンドが振り分けられていることがわかります。

```rust
// src/main.rs
fn run() -> Result<i32> {
    let mut raw = std::env::args_os().skip(1);
    let Some(action) = raw.next() else {
        eprintln!("{}", usage::all());
        return Ok(2);
    };
    let action = action.to_str().ok_or("arguments must be UTF-8")?;
    if action == "__nat" {
        vmm::nat_worker(raw)?;
        return Ok(0);
    }
    if action == "__action_monitor" {
        // ...
    }
    let mut args = Args::parse(raw)?;
    // Internal commands get absolute paths: ProxyCommand from editors may run
    // without OMVM_HOME or OMVM_CONFIG_DIR, and the relay and worker need no state directory checks.
    // Keep __proxy's arguments unchanged: a stopped VM's ssh_config, written by an
    // earlier release, still invokes it.
    match action {
        "__complete" => completion::complete(&args.rest()),
        "--help" | "-h" | "help" => println!("{}", usage::all()),
        _ if matches!(args.peek(), Some("--help" | "-h")) => println!("{}", usage::help(action)),
        "--version" => println!("{} {VERSION}", env!("CARGO_PKG_NAME")),
        "completion" => completion::script(&mut args)?,
        // ... __proxy, __ssh_relay, __worker, __build ...
        _ => command(action, args)?,
    }
    Ok(0)
}
```

ここで登場するプロセスの役割を整理しましょう。

| 実行形態 | 寿命 | 役割 |
| --- | --- | --- |
| `omvm <subcommand>` | コマンド実行中のみ | ユーザーが実行する CLI。状態ディレクトリのロック取得、ワーカーの起動・停止、または `ssh`/`scp` への `exec` を行う |
| `omvm __worker` | VM の起動から電源断まで | 起動中の VM 1台につき1つ存在するワーカープロセス。`setsid` で端末から切り離され、`<VM>/lease` のロックを保持し、`libkrun` で VM を実行する |
| `omvm __nat` | VM の起動から電源断まで | NAT が有効な VM ごとにワーカーの子プロセスとして起動される。`<VM>/nat.lease` を保持し、`crates/omvm-nat` でゲストの外部 IPv4 通信とポート転送を担う |
| `omvm __build` | `omvm init` の実行中のみ | ベースイメージ（`.base/base.img`）を構築するためだけに起動される使い捨ての VM プロセス |
| `omvm __proxy` | SSH 接続中のみ | `<VM>/ssh_config` の `ProxyCommand` から呼ばれる。VM が停止していれば自動で起動し、標準入出力を `<VM>/ssh.sock` に中継する |
| `omvm __ssh_relay` | 内部 SSH 接続中のみ | `init.sh` の実行時や `/etc/hosts` の更新時に使われる。停止中 VM の自動起動は行わず、稼働中の指定ワーカーにのみ接続して中継する |
| `omvm __action_monitor` | ホストアクション1回の実行中のみ | ゲストからホストアクションが呼ばれた際、ワーカーから起動される補助プロセス。継承した FD を閉じ、独立したプロセスグループでスクリプトを実行・監視する |
| `omvm __complete` | タブ補完の一瞬のみ | Bash / Zsh の補完スクリプトから呼ばれ、補完候補を標準出力に書き出す |

注目すべき細部として、`__nat` と `__action_monitor` は `Args::parse(raw)` を通さず、`std::env::args_os()` のイテレータ `raw` から直接引数を処理しています。特に `__action_monitor` では、ゲストから渡されるホストアクションの引数が任意のバイト列（非 UTF-8 を含む可能性のある `OsString`）を取りうるため、`OsString` のまま `action::monitor::run` に引き渡しています。

### `omvm start` から SSH の応答まで

`omvm start` を実行してからゲストが SSH に応答するまで、これらのプロセスは次のように連携します。

```mermaid
sequenceDiagram
    box ホスト
        participant CLI as omvm start
        participant Worker as omvm __worker
        participant NAT as omvm __nat
    end
    box ゲスト
        participant Init as /omvm-init
        participant Sshd as sshd
    end

    CLI->>Worker: VM の lease を渡して起動
    Worker->>NAT: 起動（NAT が有効な場合）
    par
        CLI->>CLI: ssh.sock で SSH の応答を待つ
    and
        NAT->>NAT: 転送ポートを bind
    and
        Worker->>Worker: libkrun を読み込み、ディスクと vsock ポートを追加
    end
    NAT-->>Worker: 準備完了
    Worker->>Init: krun_vmm_run_and_exit：カーネル、libkrun の init の順に起動
    Init->>Init: ディスクのマウントとネットワークの設定
    Init->>Init: SSH の中継を開始（vsock 22 番ポート）
    Init->>Init: overlay をマウント
    Init->>Sshd: pivot_root で overlay に切り替えて起動
    Sshd-->>CLI: 中継と ssh.sock を通じて SSH の応答
    Note over Worker,Sshd: ゲストが電源を切るまで VM は動き続け、電源断とともにワーカーも終了
```

ワーカーは第2章、ゲストは第3章、SSH の待機は第5章、NAT 子プロセスは第6章で詳しく説明します。

## 1.4 状態ディレクトリ（`$OMVM_HOME`）の構造

管理デーモンを持たない代わりに、`omvm` はすべての永続状態と実行時ソケットを `$OMVM_HOME`（既定値は `~/.local/share/omvm`）という1つのディレクトリ配下に集約しています。

```text
$OMVM_HOME/
├── .base/                             # 全 VM の雛形となるベース（root/, base.img, versions, format）
├── .bin/<dev>-<inode>-<mtime>/omvm    # 実行中ワーカーが使うバイナリのハードリンク
├── .templates/<disk>-<GiB>g-<ver>.img # 既定サイズのフォーマット済み空ディスクのキャッシュ
├── .images/<イメージ名>/               # omvm image create で保存されたイメージ
├── .locks/
│   ├── .state                         # ベース・イメージ・テンプレートを守る状態ロック
│   ├── .networks                      # networks.conf の更新を直列化するネットワークロック
│   └── <VM名>                          # VM ごとの操作を直列化するライフサイクルロック
├── networks.conf                      # プライベートネットワークの定義・IP 割り当て・世代番号
└── <VM名>/                             # 個別の VM のディレクトリ
    ├── config                         # CPU、メモリ、ポート転送などの設定テキスト
    ├── root/                          # Alpine minirootfs を剪定した起動用ルート（virtio-fs）
    ├── base.img                       # 読み取り専用の Ubuntu ルート（.base/base.img へのハードリンク）
    ├── overlay.img                    # ルート（/）への書き込みを保持する ext4 スパースイメージ
    ├── storage.img                    # /storage 用の ext4 スパースイメージ
    ├── provisioned                    # init.sh が成功すると作られる空ファイル
    ├── id_ed25519                     # ホストからこの VM にログインするための秘密鍵
    ├── guest-config/                  # ゲストの公開鍵 (key.pub) と SSH ホスト鍵
    ├── known_hosts                    # この VM のホスト鍵を記録した専用 known_hosts
    ├── ssh_config                     # Host <VM名>.omvm の OpenSSH クライアント設定
    ├── lease                          # ワーカーが flock を保持し、PID とバージョンを書き込むファイル
    ├── nat.lease                      # omvm __nat 子プロセスが終了するまで flock を保持するファイル
    ├── console.log                    # 直近の起動におけるゲストコンソールとワーカーの標準エラー出力
    └── *.sock                         # 実行中に作られる Unix ソケット群（ssh, ctl, freeze, action, actctl, net）
```

`src/vm.rs` の `state_dir` 関数では、この状態ディレクトリを開く際にパーミッションを厳密に検査しています。

```rust
// src/vm.rs
pub fn state_dir(home: &Path) -> Result<PathBuf> {
    let path = state_path(home);
    file::create_private_dir(&path)?;
    let meta = fs::metadata(&path)?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(err(
            "OMVM_HOME must be owned by the current user and not writable by others",
        ));
    }
    file::create_private_dir(&path.join(lock::DIR))?;
    Ok(path.canonicalize()?)
}
```

OpenSSH クライアントは、設定ファイル（`ssh_config`）や秘密鍵が他ユーザーから書き込み可能な場所にあるとセキュリティエラーとして接続を拒否します。また、最後に `path.canonicalize()` でシンボリックリンクを解決した絶対パスに変換しています。これは、macOS において `/var` や `/tmp` が `/private/var`、`/private/tmp` へのシンボリックリンクになっており、パスの表記ゆれがあるとプライベートネットワークで通信相手のソケットパス（`from.as_pathname()`）を照合する際に不一致が起きるためです。

また、`src/vm/create.rs` の `NewVm::new` には、Unix ドメインソケットに関する OS の制限を踏まえた検査があります。

```rust
// src/vm/create.rs
/// macOS limits a Unix socket path to 103 bytes plus the terminating NUL.
const MAX_SOCKET_PATH: usize = 103;

impl NewVm {
    pub fn new(state: &Path, name: &str) -> Result<Self> {
        let vm = Vm::named(state, name)?.lock()?;
        if vm.dir().try_exists()? {
            return Err(err(format!("VM {name} already exists")));
        }
        if vm
            .sockets()
            .iter()
            .any(|path| path.as_os_str().len() > MAX_SOCKET_PATH)
        {
            return Err(err(
                "VM path is too long for its sockets; use a shorter name or OMVM_HOME",
            ));
        }
        Ok(Self(vm))
    }
}
```

Unix ドメインソケットのアドレス構造体 `sockaddr_un` のパス格納フィールド（`sun_path`）は、Linux では 108 バイト、macOS（BSD 系）では 104 バイト（終端の NUL 文字を除くと 103 バイト）しかありません。もし VM 名が長すぎてワーカーのソケットのパス（`<OMVM_HOME>/<VM名>/*.sock`）が 103 バイトを超えてしまうと、ディスクの準備に時間をかけた後、いざワーカーがソケットを `bind` しようとした段階で失敗してしまいます。そのため、`create` の一番最初の段階ですべてのソケットのパスの長さを検査しています。

次章からは、この VM ディレクトリを使って実際に仮想マシンを立ち上げるワーカープロセス（`src/vmm/` と `crates/omvm-libkrun`）の実装に入っていきます。
