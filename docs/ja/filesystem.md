# ファイルシステムとホスト上のファイル

[English](../filesystem.md) | 日本語

## ゲストのファイルシステム

| ゲストのパス | 実体（ホスト側） | 種類 | 寿命 |
| --- | --- | --- | --- |
| `/`（下層） | `<VM>/base.img` | ext4（ラベル `omvm-base`、読み取り専用） | VM と同じ |
| `/`（上層） | `<VM>/overlay.img` の `upper/`・`work/` | ext4（ラベル `omvm-ovl`）上の overlayfs | VM と同じ |
| `/storage` | `<VM>/storage.img` | ext4（ラベル `omvm-data`） | VM と同じ |
| `/var/lib/docker`、`/var/lib/containerd` | `/storage/docker`、`/storage/containerd` | bind mount（`run docker` 時） | VM と同じ |
| `/run`、`/tmp` | なし | tmpfs | 起動中のみ |

起動の流れ（`guest/omvm-init`）:

1. libkrun が `<VM>/root/`（Alpine minirootfs の BusyBox と musl だけを残した起動用ルート、virtiofs、読み取り専用）をルートとして起動し、`/omvm-init` を実行します。`/omvm-init` はワーカーがメモリから提供し、VM の SSH 鍵を変数に含みます。`--actions` の VM ではホストアクションのクライアント、名前、使い方も、プライベートネットワークに所属する VM では NIC と名前も含みます。
2. ネットワークの設定（[network.md](network.md)）と並行して3つのディスクをマウントします。`base.img` は読み取り専用で `/run/omvm/lower` に、`overlay.img` は `/run/omvm/disk` に、`storage.img` も合わせてマウントします。`base.img` 内の `socat` で SSH の中継を始め、`/run/omvm/lower` を下層、`/run/omvm/disk/upper` を上層とする overlayfs を `/run/omvm/root` に作ります。
3. overlay の `/run` と `/tmp` をマウントし、SSH ホスト鍵、`authorized_keys`、`sshd_config` を `/run/omvm` に書き込みます。`--actions` の VM では、`omvm-action` とホストアクションごとのそのコピーを `/run/omvm/bin` に、ホストアクションの使い方を `/run/omvm/usage` に書き込みます。これらの情報は overlay に書き込まれません。`storage.img` のマウントは `/storage` に移します。
4. `unshare -m` と `pivot_root` で overlay を新しいルートにします。SSH エージェント、プライベートネットワーク、`/etc/hosts` から消す名前、`start.d` のフックのいずれかがある VM では、`/omvm-init services` が `/etc/hosts` を更新し、SSH エージェントの中継を始めてから `sshd` を起動します。それ以外の VM は `sshd` を直接起動します。その後、外側の `omvm-init` が停止要求の中継を始めます。
5. 2 の `socat` が vsock の 22 番を `sshd` に中継します。ホスト側では libkrun が `<VM>/ssh.sock` として公開します。`start.d` のフックは `sshd` が待ち受けを始めてから実行します。

起動中の `image create` は `<VM>/freeze.sock`（vsock）を使います。4 で始める `socat` が `base.img` 内の `fsfreeze` で `overlay.img` を凍結し、ホストが改行を送るか接続を閉じると解除します。`overlay.img` は `base.img` の `/mnt` にもバインドマウントされます。overlayfs は層の中のマウントをたどらないため、ゲストのルートからは見えません。

停止要求は `<VM>/ctl.sock`（vsock）で外側の `omvm-init` に届き、`start.d` のフックの終了を待ってから（最大1秒）`stop.d` を実行し、全体を止めます。起動用ルートとベースだけを使うので、ゲスト内の sshd・socat・シェルが壊れていても停止できます（シェルが壊れている場合、`stop.d` は実行されません）。

`start --rescue` では、`/` の上層を使い捨ての tmpfs にし、VM 本来のルートを `/rescue` にマウントします。`overlay.img` や `storage.img` がマウントできなくても起動を続けます。ただし、両方のイメージファイルがホスト上に必要です。

`base.img` にはゲストから書き込めません。ワーカーは起動のたびに、実行中のバイナリからネットワークなどの値を埋め込んだ `omvm-init` を作ります（`src/vmm/mod.rs`）。`<VM>/root/` には書き込みません。

ゲストの apt は、ディスク使用量を抑えるため `/etc/apt/apt.conf.d/90omvm` で既定値を変えています（パッケージリストの圧縮保存、キャッシュをメモリ上に作成、ダウンロードした `.deb` を残さない、接続のタイムアウト）。VM 内でこのファイルを編集するか、後に読まれる `99local` などで上書きできます。

`/etc/dpkg/dpkg.cfg.d/90omvm` で `force-unsafe-io` を設定しているため、dpkg は展開したファイルを1つずつ同期しません。代わりに、apt が dpkg を実行するたびに、その後で `sync` を実行します（上記の設定ファイルの `DPkg::Post-Invoke`）。インストール中や、`dpkg -i` を直接実行した直後に、ホストのクラッシュやワーカーの強制終了で VM が止まると、パッケージが壊れることがあります。

### 容量と使い分け

| オプション | 容量の対象 | イメージ・クローン |
| --- | --- | --- |
| `--overlay` | `overlay.img`。`/` に書き込める量 | 含まれる |
| `--disk` | `storage.img`（`/storage`） | 含まれない |

下層は容量を消費しません。どちらのディスクもスパースファイルで、ホストで消費されるのは書き込んだ分だけです。`discard` 付きでマウントしているので、ゲストで削除した分はホストにも返ります。`overlay.img` が一杯になると、apt や git も含めて `/` のどこにも書き込めなくなります。

Rust の `target/` のように大きくなるビルド成果物は、次の基準で置き場所を選びます。

- リポジトリの `target`（既定）：イメージに含まれ、そこから作る VM はビルド済みの状態で始まります。必要に応じて `--overlay` で広げます。
- `/storage/target`：イメージが小さく保たれ、`target/` が膨らんでも `/` は影響を受けません。新しい VM では毎回フルビルドになり、容量は Docker と共有します。

`/storage` に置く場合は `~/.cargo/config.toml` で指定します。シェルの rc を読まないプロセス（Zed の rust-analyzer など）にも設定が効きます。

```toml
[build]
target-dir = "/storage/target"
```

## イメージ

### 保存されるもの

`omvm image create` は次の4つをコピーします（`base::copy` と `vm::copy_overlay`）。

| 項目 | 内容 |
| --- | --- |
| `root/` | 起動用ルート |
| `base.img` | Ubuntu Base に OpenSSH と socat を加えたルート（overlay の下層） |
| `overlay.img` | ルートへの変更すべて。apt で入れたパッケージ、`/etc`、`/home/ubuntu` 配下（`~/apps`、`mise` のツール、シェル履歴、各ツールの認証情報など） |
| `provisioned` | `init.sh` の実行済みマーカー。あると `start` で `init.sh` を省略する |

### 保存されないもの

| 項目 | 理由 |
| --- | --- |
| `storage.img`（`/storage`、Docker のイメージ・コンテナ・ボリューム） | コピー対象外。新しい VM では空のディスクが作られる。Docker 本体は overlay にあるため保存される |
| `config`（CPU・メモリ・ポート・ホストアクションのタイムアウト、NAT・SSH エージェント・ホストアクション・入れ子仮想化の利用有無）と所属ネットワーク | `create` と `update` の引数で決まる |
| VM ディレクトリのその他のファイル（鍵、ソケット、ログなど。[ホスト上のファイル](#ホスト上のファイル)を参照） | VM ごと、または実行中に作られる |
| `/run`、`/tmp` | tmpfs |

### 仕組み

- コピー：`disk::clone`。macOS は `clonefile(2)` でディレクトリツリーを1回でクローンし、Linux とその他のファイルシステムでは `cp -a --reflink=auto --sparse=always`。クローン可能なファイルシステムではブロックを共有するため、10 GiB の `overlay.img` でもすぐに終わり、容量も増えません。非対応なら通常のコピーです。`base.img` は作成後に書き込まれないため、`base::copy` はハードリンクにします。VM とイメージはそのブロックとホストのページキャッシュを共有します。
- 公開：`.images/.staging-<PID>/` に作ってから `rename` で `.images/<名前>` にします。同名のイメージがあれば失敗します。
- 排他：`.locks/.state` の `flock` で、保存・削除・`create` のディスク準備を直列化します。保存元 VM はライフサイクルロック（`.locks/<VM名>`）を取ります。
- 起動中の保存：`lifecycle::while_frozen` がゲストの `overlay.img` を凍結している間にコピーします。凍結時に dirty page が書き出されるため、未同期のデータも含め、ジャーナルが空の整合した状態で保存されます。凍結中は `/` への書き込みが待たされますが、クローンならすぐ終わります。`omvm` が途中で失敗したり強制終了されたりしても、接続が閉じるので凍結は解除されます。`init.sh` の実行中は保存できません。
- `create --image`：同じ4つを新しい VM ディレクトリにコピーし、`storage.img` と `guest-config/` を新規に作ります。`--overlay` を指定すると、コピー後に `overlay.img` の容量を変更します。古いイメージから作っても、起動時に `omvm-init` が現在のバイナリの内容に置き換わります。

## ホスト上のファイル

### `OMVM_HOME`（既定値は `~/.local/share/omvm`）

`omvm` が作るファイルは、すべてこの中にあります。場所は OS によらず `$HOME` を基準に決まり、`XDG_DATA_HOME` や macOS の `~/Library` は使いません。

```text
$OMVM_HOME/
├── .base/{root/,base.img,versions,format} # ベース。VM ごとに複製する
├── .bin/<dev>-<inode>-<mtime>/omvm        # ワーカーが実行する omvm（ハードリンクまたはコピー）。実行中のワーカーがないものは start・delete で消える
├── .templates/<disk>-<GiB>g-<version>.img # 既定サイズの空の overlay.img・storage.img。VM ごとに複製する
├── .staging-<PID>/  .trash-<PID>/         # create・init・delete の中断時に残り、次の create・init で消える
├── .previous-.base/                       # init の中断時に残り、次にベースを使うコマンドで復元または削除される
├── networks.conf                          # プライベートネットワーク：サブネット、所属 VM とアドレス、再割り当てを保留中のアドレス、世代
├── .locks/
│   ├── .state                            # 状態ディレクトリ全体のロック
│   └── <VM名>                             # VM ごとのロック。omvm delete 後も残る
├── .images/
│   ├── .staging-<PID>/  .trash-<PID>/     # 保存・削除の中断時に残り、次の保存で消える
│   └── <イメージ名>/{root/,base.img,overlay.img,provisioned,format}
└── <VM名>/
    ├── config                             # create と update で指定した設定
    ├── root/                              # 起動用ルート
    ├── base.img                           # ゲストのルート（下層、読み取り専用）
    ├── overlay.img  storage.img           # スパースファイル
    ├── overlay.resize  storage.resize     # update 中断時に残る
    ├── provisioned                        # init.sh の実行済みマーカー
    ├── id_ed25519                         # omvm がログインに使うクライアント鍵
    ├── guest-config/                      # key.pub, ssh_host_ed25519_key(.pub)
    ├── known_hosts                        # VM のホスト鍵（外部 SSH クライアントからも参照）
    ├── ssh_config                         # omvm と外部 SSH クライアントが使う Host 設定
    ├── ssh.sock                           # ゲストの sshd（vsock）につながる Unix ソケット
    ├── ctl.sock                           # 停止要求を受ける Unix ソケット（vsock）
    ├── freeze.sock                        # image create が overlay.img を凍結する Unix ソケット（vsock）
    ├── agent.sock                         # --ssh-agent のみ。ゲストからの SSH エージェントの要求を受ける Unix ソケット（vsock）
    ├── action.sock                        # --actions のみ。ゲストからのホストアクションの要求を受ける Unix ソケット（vsock）
    ├── actctl.sock                        # --actions のみ。CLI が実行中のホストアクションを一覧表示・キャンセルする Unix ソケット
    ├── net.sock                           # 同じネットワークの VM のワーカーからフレームを受ける Unix ソケット
    ├── nat.sock                           # 旧パス。残ったソケットは削除するが、新しい NAT は作成しない
    ├── hosts-generation                   # ゲストが最後に名前を受け取ったプライベートネットワークの世代
    ├── rescue                             # 直近の起動が --rescue なら存在する
    ├── nat.lease                          # NAT 子プロセスが解放するロック
    └── lease  console.log                 # lease はワーカーが保持し、その PID と omvm のバージョンを記録する
```

VM ごとの `ssh_config` には `OMVM_HOME`、起動に使われた `omvm` のパス（Homebrew などのリンクは解決しない）、設定ディレクトリのパスが入るため、これらは UTF-8 で改行、`"`、`\`、`$`、`%`、`` ` `` を含まないパスにしてください。macOS の Unix ソケットの長さ制限のため、`<状態ディレクトリ>/<VM名>/freeze.sock` は 103 バイト以内にします。VM 名は 63 文字以内かつ「90 − 状態ディレクトリの実パスのバイト数」文字以内です。たとえば `/Users/alice/.local/share/omvm`（30 バイト）なら 60 文字までです。

E2E テストは `/tmp/omvm-e2e.XXXXXXXX` を使い、終了時に削除します。テスト用の VM を削除できなかった場合は残ります。

### `OMVM_HOME` の外

| 場所 | 作成者 | 内容 |
| --- | --- | --- |
| `${CARGO_HOME:-~/.cargo}/bin/omvm`、`.crates.toml`、`.crates2.json` | `cargo install` | バイナリとインストール記録。`cargo uninstall omvm` で消える |
| リポジトリの `target/` | `cargo build` | ビルド成果物 |
| `~/.ssh/config` の `Include` 行 | ユーザー | 各 VM の `ssh_config` を読み込む。外部 SSH クライアント・Zed 向け |
| シェルの設定ファイル | ユーザー | `OMVM_HOME`、`PATH` など |
| Zed の接続履歴・設定 | Zed | `omvm url` の `ssh://<VM名>.omvm/...` で開いた接続。設定は `~/.config/zed/`、履歴は macOS では `~/Library/Application Support/Zed/`、Linux では `~/.local/share/zed/` |
| macOS: Homebrew（`/opt/homebrew`）のパッケージ | ユーザー | `brew install rhoboro/tap/omvm` で入れた omvm、libkrun、libkrunfw、e2fsprogs。他のソフトと共有しうる |
| Linux: ディストリビューションのパッケージまたは `make install` | ユーザー | libkrun、libkrunfw、e2fsprogs。ソースからビルドした libkrun は既定で `/usr/local` に入る |

`omvm` が作らないもの: `~/.ssh/known_hosts`（`UserKnownHostsFile` に VM ごとのファイルを指定するため）、launchd / systemd のサービス、キーチェーンの項目、`~/.config` のファイル。

### 実行中のプロセス

VM は `omvm __worker <VMディレクトリ> <fd> <設定ディレクトリ>` プロセス（`setsid` で切り離し済み）として動きます。NAT 有効時は `omvm __nat` 子プロセスが接続済み Unix データグラムソケットと NAT lease のファイルディスクリプターを受け取り、通信を中継します。実行中のホストアクションごとに、補助プロセスの `omvm __action_monitor` も動きます。ワーカーが `<VM名>/lease` の `flock` を保持している間は、VM が起動中とみなされます。
