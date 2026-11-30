# One More VM の使い方

[English](../usage.md) | 日本語

## 基本的な使い方

[config/](../../config/README.ja.md) のサンプルを `~/.config/omvm/` に置いた場合の例です。

コミットには Git のユーザー名とメールアドレスが必要になるため、[`init.sh`](../../config/init.sh) で設定しておきます。

Zed などの SSH クライアントから `<VM名>.omvm` で接続できるように、`~/.ssh/config` の最初の `Host` より前に次を一度だけ追加しておきます。

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

### 開発用の VM の作成

```bash
# ホストの SSH エージェントとホストアクションを有効にし、8080 番ポートを転送
omvm create myvm --ssh-agent --actions -p 8080:8080
# リポジトリを ~/apps/ に clone（scripts/clone.sh）
omvm run myvm clone org/repo
# Docker を導入（scripts/docker.sh）
omvm run myvm docker
# VM 内に SSH でログイン
omvm ssh myvm
# 任意の SSH クライアントから接続
zed "$(omvm url myvm)/home/ubuntu/apps/repo"
```

### コードの変更から PR の作成まで

```bash
omvm ssh myvm
~$ cd ~/apps/repo
~$ git switch -c fix-typo
~$ git commit -am 'Fix typo'
# ホストの SSH エージェントで署名して push
~$ git push -u origin fix-typo
# ホストの gh コマンドで main 向けの PR を作成（actions/main-pr）
~$ main-pr --title 'Fix typo' --body 'Fix a typo in the README.'
```

### イメージによる VM 作成の高速化

```bash
# init.sh まで実行した VM を default イメージとして保存
omvm image create myvm default
# 以降の create は default イメージから作成
omvm create myvm2 --ssh-agent --actions -p 8081:8080
```

### VM の停止と削除

```bash
omvm stop myvm
omvm delete myvm
```

## 環境変数

- `OMVM_HOME`: 状態ディレクトリ。既定は `~/.local/share/omvm` です。このディレクトリ内はユーザーが直接編集することを想定していません。
- `OMVM_CONFIG_DIR`: 設定ディレクトリ（`init.sh`、`scripts/`、`actions/`）。既定は `~/.config/omvm` です。
- `OMVM_SSH_AGENT`: `1` にすると、`create` に `--ssh-agent` を指定した状態になります。
- `OMVM_ACTIONS`: `1` にすると、`create` に `--actions` を指定した状態になります。
- `OMVM_DEFAULT_CPU`、`OMVM_DEFAULT_MEM`: `create` の `--cpu` と `--mem` の既定値。

`OMVM_HOME` を変えた場合は、[`~/.ssh/config` の `Include`](#基本的な使い方) のパスも合わせます。

## コマンド

オプションは `omvm --help` で確認できます。

| コマンド | 説明 |
| --- | --- |
| `init` | Ubuntu ベースを作成、または作り直す |
| `create NAME` | VM を作成して起動する |
| `start NAME` | VM を起動する |
| `stop (NAME \| --all)` | VM を停止する |
| `update NAME` | 停止中の VM の設定を変える |
| `list` | VM の一覧と状態を表示する |
| `ssh NAME` | VM に SSH 接続する |
| `url NAME` | Zed などで開く SSH URL を出力する |
| `run NAME SCRIPT [ARG...]` | ゲストスクリプトを実行する |
| `cp SRC DST` | ホストと VM の間でコピーする。VM 側は `NAME:/絶対パス` |
| `forward NAME PORT` | ポートを一時的に転送する |
| `image create NAME IMAGE` | VM をイメージに保存する |
| `image list` | イメージの一覧を表示する |
| `image delete (IMAGE \| --all)` | イメージを削除する |
| `delete (NAME \| --all)` | VM を削除する。起動中の VM には `-f` が必要 |

`ssh`、`run`、`cp`、`forward` はいずれも停止中の VM を起動しますが、`init.sh` は実行されません。

## VM の作成と変更

`create` の既定値は 1 vCPU、メモリ 1 GiB、`--disk`（Docker 用の `/storage`）10 GiB、`--overlay`（ホームディレクトリを含むルートの書き込み層）20 GiB です。`-p HOST:GUEST` は `127.0.0.1` の TCP ポートを転送します。SSH は vsock を通るため、ポートの割り当ては不要です。

`--nested` はゲストに入れ子仮想化（`/dev/kvm`）を提供し、設定に保存します。Apple M3 以降と macOS 15 以降、または入れ子の KVM が有効な Linux が必要です。

イメージを使わずに `create` すると、Ubuntu ベースから VM を作り、`init.sh` を実行します。ベースは必要になったときに自動で作ります。`omvm init` で事前に作成するか、現在のパッケージで作り直せます（ネットワークが必要）。ベースの作り直しは既存の VM やイメージに影響しません。

`update` は停止中の VM の指定した項目だけを変えます。

## SSH 認証

`create` は VM 専用の SSH 鍵を生成し、`ubuntu` ユーザーでログインできるようにします。`ubuntu` はパスワードなしで `sudo` を使えます。

`--ssh-agent` を有効にした VM では、ゲスト内の署名にホストの SSH エージェント（`SSH_AUTH_SOCK`）を使います。ゲスト内のプロセスはエージェントのすべての鍵で署名を依頼できるため、信頼できる VM だけで有効にしてください。

この設定は VM ごとに保存されて `omvm list` の `SSH-AGENT` 列に表示され、`omvm update myvm --ssh-agent` または `--no-ssh-agent` で変更できます。有効な場合、`ssh-add -L` で鍵が表示されなければ `create` と `start`（`--rescue` を除く）は失敗します。

## Zed と外部 SSH クライアント

`omvm url` は `ssh://<VM名>.omvm` を出力します。Zed では `zed "$(omvm url myvm)/home/ubuntu/apps/repo"` のように開きます。`ssh <VM名>.omvm` でも接続できます。いずれも[基本的な使い方](#基本的な使い方)の `Include` が必要です。停止中の VM は接続時に起動します。

## ゲストスクリプト

ゲストスクリプトは設定ディレクトリに置くシェルスクリプトで、ゲストの `ubuntu` ユーザーとして実行されます。`set -eu`、カレントディレクトリ `/home/ubuntu` で動きます。実行のたびにホストから渡すので、変更は既存の VM にも反映されます。

### `run`

`run NAME SCRIPT [ARG...]` は `~/.config/omvm/scripts/SCRIPT.sh` を実行します。`ARG` はスクリプトの位置パラメータになります。

```bash
# ~/.config/omvm/scripts/web.sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends neovim ripgrep
cd ~/apps/repo && ~/.local/bin/mise install
```

### `init.sh`

`~/.config/omvm/init.sh` は特殊なゲストスクリプトで、新しい VM の初回起動時に自動で一度だけ実行されます。失敗した場合は `omvm start` で再実行されます。イメージから作った VM では、実行済みの記録がイメージに含まれるため実行されません。

### 起動・停止のフック

`/etc/omvm/start.d/` の実行可能ファイルは VM の起動のたびに、`/etc/omvm/stop.d/` の実行可能ファイルは停止のたびに実行されます。`docker.sh` はここに登録して、Docker のデーモンを起動・停止します。

## ホストアクション

`omvm create myvm --actions` で作成した VM では、ホストの `~/.config/omvm/actions/NAME` をゲストから `NAME` コマンドとして実行できます。ホストアクションは実行権限とシバンのあるファイルです。

例えば [config/actions/main-pr](../../config/actions/main-pr) は、ゲストの現在のブランチから main 向けの PR を作成します。`gh` は権限を細かく絞りにくいコマンドですが、ホストアクションにすればゲストに許す操作だけを提供できます。

```sh
# ゲスト
main-pr --title 'Fix typo' --body-file - < body.md
```

スクリプトはホストのユーザーで、`$HOME` をカレントディレクトリとして、VM を起動したコマンド（`omvm start` や Zed などの SSH クライアントなど）の環境変数で実行されます。引数と標準入力はゲストから渡り、出力はゲストに表示されます。標準入力が端末でなければ、ゲストのコマンドは要求を送る前にそれを最後まで読みます。バックグラウンドジョブやパイプを開いたままにするツールなど、標準入力が閉じない場所では `</dev/null` を付けます。終了コードはゲストのコマンドの終了コードになります。ホストが要求を拒否した場合は 255 です。ゲストのコマンドを中断しても、スクリプトは止まりません。同時に実行できるスクリプトは4つまでで、それを超える要求はどれかが終わるまで拒否されます。

スクリプト実行時の環境変数には、次の値が設定されます。`OMVM_GIT_*` は Git リポジトリ内でだけ設定されます。

| 変数 | 値 |
| --- | --- |
| `OMVM_VM` | VM 名 |
| `OMVM_PWD`、`OMVM_UID`、`OMVM_GID` | 呼び出し元のカレントディレクトリ、UID、GID |
| `OMVM_GIT_ROOT` | リポジトリのルート |
| `OMVM_GIT_BRANCH`、`OMVM_GIT_HEAD` | 現在のブランチ名、HEAD のコミット ID |
| `OMVM_GIT_REMOTE`、`OMVM_GIT_REMOTE_URL` | 現在のブランチの upstream のリモート（なければ `origin`）の名前と URL |

2 行目に `# Usage: ARG...` の形式で引数を、3 行目に `# SUMMARY` の形式で概要を書きます。`omvm-action` を引数なしで実行すると、ホストアクションの名前とともに一覧します。

```sh
#!/bin/sh
# Usage: --title TITLE --body BODY
# Opens a PR from the current branch to main.
```

```sh
# guest
$ omvm-action
gopen
    Opens the current repository on GitHub.
main-pr --title TITLE (--body BODY | --body-file -) [--draft]
    Opens a PR from the current branch to main.
```

ホストアクションのコマンドと一覧は VM の起動時に作られます。ゲストの同名のコマンドや、起動後に追加したホストアクションは `omvm-action NAME [ARG...]` で呼べます。

ゲスト内のどのプロセスもホストアクションを呼べます。`OMVM_*` の値も無条件で信頼しないようにしてください。

## イメージ

`image create` で VM をイメージに保存し、`create --image IMAGE` で新しい VM の土台にできます。明示的に指定しない場合は、`default` という名前のイメージがあれば使います。`default` がなければ、または `--no-image` を付ければ、Ubuntu ベースから作成します。`init.sh` やベースを更新しても、保存済みのイメージには反映されません。`/home/ubuntu` の認証情報もイメージに含まれます。

イメージを使う場合、`create --overlay` はコピーしたオーバーレイをリサイズします。リサイズに失敗した場合、VM は作成されません。

```sh
# 最新の init.sh で default を作り直す
omvm create tmp --no-image
omvm image delete default
omvm image create tmp default
omvm delete tmp -f
```

保存される内容は [filesystem.md](filesystem.md#イメージ) を参照してください。

## OAuth の localhost コールバック

1. VM 内で CLI のログインを開始し、コールバックを待っている状態にします。認証 URL の `redirect_uri` でポートを確認します。
2. ホストの別の端末で、確認したポートを指定して `omvm forward myvm 49152` のように実行します。転送中はコマンドが前面に残ります。
3. ホストのブラウザで CLI が表示した認証 URL をそのまま開きます。ログインが終わったら、転送側の端末で Ctrl+C を押します。

`forward` はホストの `127.0.0.1` からゲストの同じポートへ一時的に転送します。VM の再起動や `-p` の設定は不要です。

## トラブルシュート

- 起動に失敗したら `<状態ディレクトリ>/<VM名>/console.log` を確認します。
- macOS で `VmSetup(VmCreate)` が出る場合は、`codesign -d --entitlements - --xml "$(command -v omvm)"` で `com.apple.security.hypervisor` を、`sysctl -n kern.hv_support` で `1` を確認します。
- `create` が途中で失敗した VM は、`omvm start <VM名>` で再試行するか `omvm delete <VM名> -f` で削除します。
- 設定が壊れた VM は `omvm list` に `broken` と出ます。`omvm delete <VM名> -f` で削除できます。
- sshd などを壊して起動できなくなった VM は `omvm start <VM名> --rescue` で起動し、`omvm ssh <VM名>` から `/rescue` を直します（例: `sudo chroot /rescue apt-get install --reinstall openssh-server`）。`/` への変更は破棄され、SSH エージェントは使えません。`omvm stop` してから通常どおり `start` します。
- `run` の途中で SSH が切れる場合は、メモリ不足の可能性があります。`omvm update myvm --mem 3G` などでメモリを増やします。
- `omvm stop` が終わらない場合は `omvm stop <VM名> -f` で強制終了します。
- `omvm` をアップデートした場合、起動中の VM を `omvm stop` と `omvm start` で再起動してください。それまでは `image create` で保存できません。
