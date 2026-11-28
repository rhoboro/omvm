# One More VM の導入

[English](../installation.md) | 日本語

## プラットフォーム

Linux・macOS ともに libkrun は 1.19.8 以降の 1.x に対応します。

### Linux

```sh
sudo apt install e2fsprogs passt
```

`/dev/kvm` の権限が足りない場合は `sudo usermod -aG kvm "$USER"` を実行し、ログインし直します。

libkrun の対応バージョンのパッケージがなければ、[タグ `v1.19.8` のソース](https://github.com/libkrun/libkrun/tree/v1.19.8)から `make BLK=1 NET=1 && sudo make BLK=1 NET=1 install` で入れます。libkrunfw は[リリース](https://github.com/libkrun/libkrunfw/releases/latest)から取得します。

### macOS

```sh
brew install rhoboro/tap/omvm
```

formula は `omvm` をソースからビルドし、依存パッケージも入れます。自分でビルドする場合は `brew install libkrun libkrunfw e2fsprogs libslirp` で依存パッケージを入れ、[ビルド](#ビルド)の手順に従います。

## ビルド

```sh
git clone https://github.com/rhoboro/omvm.git
cd omvm
cargo install --locked --path .
```

macOS では、`cargo build` と `cargo install` がバイナリに Hypervisor のエンタイトルメントを自動で署名します（`.cargo/config.toml` と `scripts/link-sign.sh` を参照）。Cargo はこの設定をカレントディレクトリから読むため、`cargo install --git` では署名されません。

## 環境変数

- `OMVM_HOME`: 状態ディレクトリ。既定は `~/.local/share/omvm` です。
- `OMVM_CONFIG_DIR`: 設定ディレクトリ（`init.sh`、`scripts/`、`actions/`）。既定は `~/.config/omvm` です。`ProxyCommand` で起動する VM は、最後に `omvm` から起動したときの設定ディレクトリを使います。
- `OMVM_SSH_AGENT`: `1` にすると、`create` に `--ssh-agent` を指定した状態になります（無効は `0`、空、未設定）。`--no-ssh-agent` が優先されます。
- `OMVM_ACTIONS`: `1` にすると、`create` に `--actions` を指定した状態になります。`--no-actions` が優先されます。
- `OMVM_DEFAULT_CPU`、`OMVM_DEFAULT_MEM`: `create` の `--cpu` と `--mem` の既定値。

## SSH 認証

`create` は VM 専用のクライアント鍵（`<VM名>/id_ed25519`）を生成し、公開鍵をゲストに登録します。`omvm` と生成される `ssh_config` はこの鍵で `ubuntu` ユーザーとしてログインし、ホストの SSH エージェントを使いません。`ubuntu` はパスワードなしで `sudo` を使えます。

`omvm create myvm --ssh-agent` で作成した VM では、ゲスト内の署名にホストの SSH エージェントを使います。ゲスト内のプロセスはエージェントのすべての鍵で署名を依頼できるため、信頼できる VM だけで有効にしてください。`create` はエージェントに鍵がないと失敗します。ゲストの `/run/ssh-agent.sock` はホストの `SSH_AUTH_SOCK` につながり、SSH のセッション（`ssh`、`run`、外部クライアント）では `SSH_AUTH_SOCK` に設定されます。ホストのソケットが変わったら VM を起動し直してください。

有効・無効は VM ごとに保存され、以降の `omvm start myvm` にも適用されます。エージェントが無効でも `omvm ssh myvm` は使えますが、SSH で Git リポジトリへアクセスする場合は別途認証が必要です。

## VM の作成と変更

`create` の既定値は 1 vCPU、メモリ 1 GiB、`--disk`（Docker 用の `/storage`）10 GiB、`--overlay`（`~/app` を含むルートの書き込み層）20 GiB です。`-p HOST:GUEST` は `127.0.0.1` の TCP ポートを転送します。SSH は vsock を通るため、ポートの割り当ては不要です。

`--nested` はゲストに入れ子仮想化（`/dev/kvm`）を提供し、設定に保存します。Apple M3 以降と macOS 15 以降、または入れ子の KVM が有効な Linux が必要です。

イメージを使わずに `create` すると、Ubuntu ベースから VM を作り、`init.sh` を実行します。ベースは必要になったときに自動で作ります。`omvm init` で事前に作成するか、現在のパッケージで作り直せます（ネットワークが必要）。ベースを使うときは、その版を `create` が表示します。ベースの作り直しは既存の VM やイメージに影響しません。

`update` は停止中の VM の指定した項目だけを変えます。`--remove-port` は `-p` より先に適用されます。ディスクの変更はコピー上で行うため、一時的な空き容量が必要です。

ゲストの apt は、ディスク使用量を抑えるため `/etc/apt/apt.conf.d/90omvm` で既定値を変えています（パッケージリストの圧縮保存、キャッシュをメモリ上に作成、ダウンロードした `.deb` を残さない、接続のタイムアウト）。VM 内でこのファイルを編集するか、後に読まれる `99local` などで上書きできます。

## OAuth の localhost コールバック

1. VM 内で CLI のログインを開始し、コールバックを待っている状態にします。認証 URL の `redirect_uri` でポートを確認します。URL から分からない場合は、ゲストの `netstat -lntp` で CLI の待ち受けポートを調べます。
2. ホストの別の端末で、確認したポートを指定して `omvm forward myvm 49152` のように実行します。転送中はコマンドが前面に残ります。
3. ホストのブラウザで CLI が表示した認証 URL をそのまま開きます。ログインが終わったら、転送側の端末で Ctrl+C を押します。

`forward` はホストの `127.0.0.1` からゲストの `127.0.0.1` の同じ TCP ポートへ、既存の SSH 接続経路で一時転送します。VM の再起動や `-p` の設定は不要です。ポートは自動検出せず、ホスト側で使用中なら失敗します。IPv6 の `::1` のみを使うツールには対応していません。ブラウザは `omvm forward` を実行しているホスト上で開いてください。

`omvm` がリモートホストで動いている場合は、ブラウザのある手元の PC でも SSH 転送を追加します。例えば、リモートで `omvm forward myvm 49152` を実行したうえで、手元で `ssh -N -L 127.0.0.1:49152:127.0.0.1:49152 user@omvm-host` を実行します。

## ゲストスクリプト

ゲストスクリプトは設定ディレクトリに置くシェルスクリプトで、ゲストの `ubuntu` ユーザーとして実行されます。`set -eu`、カレントディレクトリ `/home/ubuntu` で動きます。実行のたびにホストから渡すので、変更は既存の VM にも反映されます。

### `run`

`run NAME SCRIPT [ARG...]` は `~/.config/omvm/scripts/SCRIPT.sh` を実行します。`ARG` はスクリプトの位置パラメータになります。

```bash
# ~/.config/omvm/scripts/web.sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends neovim ripgrep
cd ~/app && ~/.local/bin/mise install
```

`run` 中に SSH が切れる場合は、メモリを `--mem 3G` 以上にします。

### `init.sh`

`~/.config/omvm/init.sh` は特殊なゲストスクリプトで、新しい VM の初回起動時に自動で一度だけ実行されます。失敗した場合は `omvm start` で再実行されます。イメージから作った VM では、実行済みの記録がイメージに含まれるため実行されません。Git のユーザー情報などはここに書きます。

### 例

リポジトリの `config/` に例（`init.sh`、`scripts/clone.sh`・`mise.sh`・`rust.sh`・`docker.sh`）があります。使うものを `~/.config/omvm/` にコピーします。

```sh
mkdir -p ~/.config/omvm/scripts
cp config/scripts/docker.sh ~/.config/omvm/scripts/
```

### 起動・停止のフック

ゲストスクリプトは、ゲストの起動・停止のたびに動くフックを登録できます。`/etc/omvm/start.d/` の実行可能ファイルは起動のたびにバックグラウンドで（出力と失敗は `console.log` に記録）、`/etc/omvm/stop.d/` の実行可能ファイルは `stop` のたびに実行されます。`docker.sh` は両方に登録し、`start` ではデーモンの起動を待たずに戻ります。起動直後の `docker` コマンドが失敗する場合は数秒待ちます。ログは `/tmp/dockerd.log` と `/tmp/containerd.log` です。

## ホストアクション

`omvm create myvm --actions` で作成した VM では、ホストの `~/.config/omvm/actions/NAME` をゲストから `NAME` コマンドとして実行できます。ゲストに認証情報を置かずに、ホストの `gh` などを使えます。

ホストアクションは実行権限とシバンのあるファイルです。

```sh
#!/bin/sh
# ~/.config/omvm/actions/pr（ホスト、chmod +x 済み）
repo=$(printf '%s\n' "$OMVM_GIT_REMOTE_URL" | sed -E 's#^(git@|https://)github.com[:/]##; s#\.git$##')
exec gh pr create --repo "$repo" --head "$OMVM_GIT_BRANCH" "$@"
```

```sh
# ゲスト
pr --title 'Fix typo' --body-file - < body.md
```

スクリプトはホストのユーザーで、`$HOME` をカレントディレクトリとして実行されます。引数と標準入力（端末は除く）はゲストから渡ります。標準入力は終わりまで読んでからスクリプトを起動します。引数と標準入力は合わせて 1 MiB までです。標準出力と標準エラー出力は、まとめてゲストの標準出力に表示されます。終了コードは返りません。同時に実行できるのは VM ごとに 4 つまでです。

ワーカーの環境変数に、次の値が加わります。`OMVM_GIT_*` は Git リポジトリ内でだけ設定されます。

| 変数 | 値 |
| --- | --- |
| `OMVM_VM` | VM 名 |
| `OMVM_PWD`、`OMVM_UID`、`OMVM_GID` | 呼び出し元のカレントディレクトリ、UID、GID |
| `OMVM_GIT_ROOT` | リポジトリのルート |
| `OMVM_GIT_BRANCH`、`OMVM_GIT_HEAD` | 現在のブランチ名、HEAD のコミット ID |
| `OMVM_GIT_REMOTE`、`OMVM_GIT_REMOTE_URL` | 現在のブランチの upstream のリモート（なければ `origin`）の名前と URL |

コマンドの一覧は VM の起動時に `/run/omvm/bin` に作られ、`PATH` の末尾に入ります。ゲストの同名のコマンドや、起動後に追加したホストアクションは `omvm-action NAME [ARG...]` で呼べます。

ゲスト内のどのプロセスもホストアクションを呼べ、`OMVM_*` も偽れます。

## Zed と外部 SSH クライアント

`omvm url` は `ssh://<VM名>.omvm` を出力します。Zed では `zed "$(omvm url myvm)/home/ubuntu/app"` のように開きます。`~/.ssh/config` の最初の `Host` より前に次を一度だけ追加すると、`ssh <VM名>.omvm` でも接続できます。接続は `ssh_config` の `ProxyCommand`（`omvm __proxy`）が VM の `ssh.sock` に中継し、停止中の VM はこのとき起動します。TCP で直接つなぐ場合は `-p 2222:22` のようにポートを割り当て、VM の `id_ed25519` で認証します。

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

## イメージ

`image create` で VM をイメージに保存し、`create --image IMAGE` で新しい VM の土台にできます。明示的に指定しない場合は、`default` という名前のイメージがあれば使います。`default` がなければ、または `--no-image` を付ければ、Ubuntu ベースから作成します。`init.sh` やベースを更新しても、保存済みのイメージには反映されません。`/home/ubuntu` の認証情報もイメージに含まれます。

```sh
# 最新の init.sh で default を作り直す
omvm create tmp --no-image
omvm image delete default
omvm image create tmp default
omvm delete tmp -f
```

保存される内容は [filesystem.md](filesystem.md#イメージ) を参照してください。

## 状態ディレクトリ

`OMVM_HOME` を変えた場合は `Include` のパスも合わせます。SSH で使うため、UTF-8 で改行、`"`、`\`、`$`、`%`、`` ` `` を含まないパスにしてください。`omvm` 本体と設定ディレクトリのパスも同様です。macOS の Unix ソケットの長さ制限のため、`<状態ディレクトリ>/<VM名>/freeze.sock` は 103 バイト以内にします。VM 名は 63 文字以内かつ「90 − 状態ディレクトリの実パスのバイト数」文字以内です。例えば `/Users/alice/.local/share/omvm`（30 バイト）なら 60 文字までです。

## トラブルシュート

- 起動に失敗したら `<状態ディレクトリ>/<VM名>/console.log` を確認します。
- macOS で `VmSetup(VmCreate)` が出る場合は、`codesign -d --entitlements - --xml "$(command -v omvm)"` で `com.apple.security.hypervisor` を、`sysctl -n kern.hv_support` で `1` を確認します。
- `create` が途中で失敗した VM は、`omvm start <VM名>` で再試行するか `omvm delete <VM名> -f` で削除します。
- 設定が壊れた VM は `omvm list` に `broken` と出ます。`omvm delete <VM名> -f` で削除できます。
- `omvm delete -f` は起動中の VM を強制終了します。`stop.d` は実行しません。
- sshd などを壊して起動できなくなった VM は `omvm start <VM名> --rescue` で起動し、`omvm ssh <VM名>` から `/rescue` を直します（例: `sudo chroot /rescue apt-get install --reinstall openssh-server`）。`/` への変更は破棄されます。`omvm stop` してから通常どおり `start` します。
- `omvm stop` が終わらない場合は `omvm stop <VM名> -f` で強制終了します。
- `omvm` を更新したら、起動中の VM を `omvm stop` と `omvm start` で再起動します。それまでは `image create` で保存できません。
