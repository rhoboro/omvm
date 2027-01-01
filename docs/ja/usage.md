# One More VM の使い方

[English](../usage.md) | 日本語

## 基本的な使い方

`~/.config/omvm/` の [`init.sh`](#initsh) は新しい VM で一度だけ実行されます。この例では Git のインストールとコミットに必要なユーザー名とメールアドレスを設定しています。

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends ca-certificates curl git

# GitHub's published host key, not an unauthenticated ssh-keyscan at boot.
install -d -m 0700 ~/.ssh
echo 'github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl' >> ~/.ssh/known_hosts
git config --global user.name 'Your Name'
git config --global user.email you@example.com
```

Zed などの SSH クライアントから `<VM名>.omvm` で接続できるように、`~/.ssh/config` の最初の `Host` より前に次を一度だけ追加しておきます。

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

### シェル補完

Bash は `~/.bashrc` に `source <(omvm completion bash)` を、Zsh は `~/.zshrc` の `compinit` より後に `source <(omvm completion zsh)` を追加します。

Tab キーでコマンド、オプション、既存の VM・イメージ・ネットワーク名を補完できます。`--image` と `--network` の値を補完するには、`=` ではなく空白で区切ります。

### 開発用の VM の作成

`clone`、`docker`、`main-pr` は [recipes.md](recipes.md) のスクリプトを置いた場合の例です。

```bash
# ホストの SSH エージェントとホストアクションを有効にし、8080 番ポートを転送
omvm create myvm --ssh-agent --actions -p 8080:8080
# リポジトリを ~/apps/ に clone（scripts/clone.sh）
omvm run myvm clone org/repo
# Docker をインストール（scripts/docker.sh）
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

### 別のホストへの VM の移動

```bash
omvm stop myvm
# SSH で直接送る
omvm export myvm | ssh other-host omvm import myvm

# ファイルに保存し、移動先のホストで取り込む
omvm export myvm > myvm.tar.gz
omvm import myvm < myvm.tar.gz
```

### VM の停止と削除

```bash
omvm stop myvm
omvm delete myvm
```

## 環境変数

- `OMVM_HOME`：状態ディレクトリ。既定は `~/.local/share/omvm` です。
- `OMVM_CONFIG_DIR`：設定ディレクトリ（`init.sh`、`scripts/`、`actions/`）。既定は `~/.config/omvm` です。
- `OMVM_SSH_AGENT`：`1` にすると、`create` に `--ssh-agent` を指定した状態になります。
- `OMVM_ACTIONS`：`1` にすると、`create` に `--actions` を指定した状態になります。
- `OMVM_DEFAULT_CPU`、`OMVM_DEFAULT_MEM`：`create` の `--cpu` と `--mem` の既定値。
- `OMVM_NAT_SUBNET`：NAT に使う IPv4 `/24` のネットワークアドレス。既定は `10.0.2.0/24` です。VM（ベース構築用を含む）の起動時に適用され、VM の設定には保存されません。ゲストの末尾は `.15`、ゲートウェイと DNS の末尾は `.2` です。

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
| `stats NAME` | 起動中の VM のリソース使用量を表示する |
| `ssh NAME` | VM に SSH 接続する |
| `exec NAME [-i] [-t] [-it] -- COMMAND [ARG...]` | VM 内でコマンドを実行する |
| `url NAME` | Zed などで開く SSH URL を出力する |
| `run NAME SCRIPT [ARG...]` | ゲストスクリプトを実行する |
| `cp SRC DST` | ホストと VM の間でコピーする。VM 側は `NAME:/絶対パス` |
| `forward NAME PORT` | ポートを一時的に転送する |
| `action (list NAME \| cancel NAME ID)` | 実行中のホストアクションを一覧表示・キャンセルする |
| `image create NAME IMAGE` | VM をイメージに保存する |
| `image list` | イメージの一覧を表示する |
| `image delete (IMAGE \| --all)` | イメージを削除する |
| `delete (NAME \| --all)` | VM を削除する。起動中の VM には `-f` が必要 |
| `export NAME` | 停止中の VM を tar.gz として標準出力に書き出す |
| `import NAME` | 標準入力の tar.gz から VM を作成する。起動はしない |
| `network create NAME` | プライベートネットワークを作成する |
| `network list` | ネットワークとサブネットを一覧表示する |
| `network inspect NAME` | ネットワークの VM、アドレス、状態を表示する |
| `network delete NAME` | VM のないネットワークを削除する |
| `completion (bash \| zsh)` | シェル補完のスクリプトを出力する |

`omvm stats dev` は Ctrl+C で止めるまで 1 秒ごとに CPU、メモリ、ネットワーク、ディスクの使用量を表示します。停止中の VM は起動しません。`omvm stats dev --interval 2 --count 3` は 2 秒ごとに 3 回表示します。

`ssh`、`exec`、`run`、`cp`、`forward` はいずれも停止中の VM を起動しますが、`init.sh` は実行されません。

`exec` はコマンドの終了ステータスを返します。標準入力を渡すには `-i`、仮想端末を割り当てるには `-t` を指定します。`-it` は標準入力が端末のときだけ使えます。`-t` がなければ、標準出力と標準エラーは分かれたままです。

```sh
omvm exec dev -i -- jq . < foo.json | head
omvm exec dev -it -- vim notes.txt
```

`stop --all` と `delete --all` は、ホストの CPU 数の半分の台数ずつ並行して VM を停止します。失敗した VM は報告され、残りの VM の停止や削除は続きます。`delete -f` は、ワーカーの停止を確認できない場合を除き、エラーがあっても削除します。

`export` にはディスク、設定、SSH 鍵が含まれます。プライベートネットワークの所属は含まれないので、`omvm update NAME --network NET` で設定します。import 先のホストは同じ CPU アーキテクチャに限ります。macOS と Linux の間でも移せます。

## VM の作成と変更

`create` は NAT が既定で有効です。外部ネットワークなしで VM を作るには `--no-nat`、明示的に有効にするには `--nat` を使います。この設定は VM ごとに保存され、`omvm list` の `NAT` 列に表示されます。VM の停止中に `omvm update NAME --nat` または `--no-nat` で変更できます。TCP を転送するには `-p HOST:GUEST`、UDP を転送するには `-p HOST:GUEST/udp` を使います。詳しくは[ポート転送](network.md#ポート転送)を参照してください。ゲストからホストの `127.0.0.1:PORT` に接続するには [`--host-port PORT`](network.md#ホストポート) を使います。SSH は vsock を通るため、どちらの場合も接続できます。

保存されたポート転送設定やホストポートがある VM は NAT を無効にできません。設定が残ったままの `--no-nat` は失敗しますが、同じ `update` で `--remove-port` や `--remove-host-port` を併用して削除できます。SSH 経由の転送は変わりません。プライベートネットワークは NAT と独立しています。

`create` のその他の既定値は 1 vCPU、メモリ 1 GiB、`--disk`（Docker 用の `/storage`）10 GiB、`--overlay`（ホームディレクトリを含むルートの書き込み層）20 GiB です。

`--nested` はゲストに入れ子仮想化（`/dev/kvm`）を提供し、設定に保存します。この設定は `update` では変更できません。Apple M3 以降と macOS 15 以降、または入れ子の KVM が有効な Linux が必要です。

イメージを使わずに `create` すると、Ubuntu ベースから VM を作り、`init.sh` を実行します。ベースは必要になったときに自動で作ります。`omvm init` で事前に作成するか、現在のパッケージで作り直せます（ネットワークが必要）。ベースの作り直しは既存の VM やイメージに影響しません。

`update` は停止中の VM の指定した項目だけを、ディスク、VM の設定、ネットワークの順に変えます。途中で失敗しても適用済みの変更は元に戻らず、エラーに表示されます。

## プライベートネットワーク

同じネットワークの VM どうしは、名前を使って IPv4 で通信できます。VM は複数のネットワークに所属できます。

```bash
omvm network create net1
omvm create db --network net1
omvm create web --network net1
omvm ssh web
~$ psql -h db.omvm
```

`network create` は `172.16.0.0/12` から空いている最初の `/24` を選びます。自動で選んだ範囲が LAN や VPN と重なる場合などは、`--subnet CIDR` で別の範囲を指定します。サブネットはプライベートアドレスで、NAT や他のネットワークと重ならないものに限ります。

VM はネットワークごとに固定のアドレスを持ちます。ゲストの `/etc/hosts` には、ネットワークを共有する VM の名前が入ります。

| 名前 | アドレス |
| --- | --- |
| `<VM>.<ネットワーク>.omvm` | そのネットワークでの VM のアドレス |
| `<VM>.omvm` | 同上。2つの VM が共有するネットワークが1つだけの場合 |

`omvm update NAME --network NET...` は停止中の VM の所属を置き換えます。残るネットワークのアドレスは変わりません。`--no-network` ですべてのネットワークから外します。VM を作成・変更・削除すると、ネットワークを共有する起動中の VM にはコマンドが終わる前に新しい名前が反映されます。停止中の VM には次の起動時に反映されます。反映できないゲストがあれば、その VM 名を示してエラーで終了します。変更そのものは保存されます。同じネットワークオプションで `update` を再実行すると、同期を再試行します。ネットワークに所属する VM の名前は、ホスト名として使えるもの（ASCII 英数字と `-`、末尾以外）に限ります。

ゲストの sshd はこれらのネットワークでは待ち受けません。フレームの経路は [network.md](network.md#プライベートネットワーク) を参照してください。

## SSH 認証

`create` は VM 専用の SSH 鍵を生成し、`ubuntu` ユーザーでログインできるようにします。`ubuntu` はパスワードなしで `sudo` を使えます。

`--ssh-agent` を有効にした VM では、ゲスト内の署名にホストの SSH エージェント（`SSH_AUTH_SOCK`）を使います。ゲスト内のどのプロセスも、鍵の一覧の取得と、すべての鍵での署名の依頼ができます。鍵の追加や削除など、それ以外の要求は拒否されます。

この設定は VM ごとに保存されて `omvm list` の `SSH-AGENT` 列に表示され、`omvm update myvm --ssh-agent` または `--no-ssh-agent` で変更できます。有効な場合、`ssh-add -L` で鍵が表示されなければ VM の起動（`--rescue` を除く）は失敗します。

## Zed と外部 SSH クライアント

`omvm url` は `ssh://<VM名>.omvm` を出力します。Zed では `zed "$(omvm url myvm)/home/ubuntu/apps/repo"` のように開きます。`ssh <VM名>.omvm` でも接続できます。いずれも[基本的な使い方](#基本的な使い方)の `Include` が必要です。停止中の VM は接続時に起動します。macOS では、こうして起動した VM は接続したアプリ（Zed など）を終了すると停止します。システム設定 > 一般 > ログイン項目と機能拡張 の「アプリのバックグラウンドアクティビティ」でそのアプリをオンにしていれば停止しません。`omvm start` で起動した VM は動き続けます。

## ゲストスクリプト

ゲストスクリプトは設定ディレクトリに置くシェルスクリプトで、ゲストの `ubuntu` ユーザーとして実行されます。`set -eu`、カレントディレクトリ `/home/ubuntu` で動きます。実行のたびにホストから渡すので、変更は既存の VM にも反映されます。

### `run`

`run NAME SCRIPT [ARG...]` は `~/.config/omvm/scripts/SCRIPT.sh` を実行します。`ARG` はスクリプトの位置パラメータになります。

```bash
# ~/.config/omvm/scripts/web.sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends neovim ripgrep
```

### `init.sh`

`~/.config/omvm/init.sh` は特殊なゲストスクリプトで、新しい VM の初回起動時に自動で一度だけ実行されます。失敗した場合は `omvm start` で再実行されます。イメージから作った VM では、実行済みの記録がイメージに含まれるため実行されません。

### 起動・停止のフック

`/etc/omvm/start.d/` の実行可能ファイルは VM の起動のたびに、`/etc/omvm/stop.d/` の実行可能ファイルは停止のたびに実行されます。[`docker.sh`](recipes.md#docker-をインストールする) はここに登録して、Docker のデーモンを起動・停止します。

## ホストアクション

`omvm create myvm --actions` で作成した VM では、ホストの `~/.config/omvm/actions/NAME` をゲストから `NAME` コマンドとして実行できます。ホストアクションは実行権限とシバンのあるファイルです。

保存された設定は `omvm list` の `ACTIONS` 列に表示されます。VM の停止中に `omvm update myvm --actions` または `--no-actions` で変更できます。レスキューモードでは、保存された設定を変更せずにホストアクションを無効にします。

たとえば [`main-pr`](recipes.md#ゲストから-main-向けの-pr-を作成する) は、ゲストの現在のブランチから main 向けの PR を作成します。`gh` は権限を細かく絞りにくいコマンドですが、ホストアクションにすればゲストに許す操作だけを提供できます。

```sh
# ゲストで実行
main-pr --title 'Fix typo' --body-file - < body.md
```

スクリプトはホストのユーザーで、`$HOME` をカレントディレクトリとして、VM を起動したコマンド（`omvm start` や Zed などの SSH クライアント）の環境で実行されます。ただし `PATH` は、VM 起動後の最初のアクションで、ホストユーザーのログインシェルを `$HOME` で `-lic` 付きで起動して取得し、起動元の `PATH` にしかないディレクトリを後ろに加えたものです。シェルが失敗するか3秒以内に終わらなければ、起動元の `PATH` を使います。どちらの場合も、VM が停止するまで同じ `PATH` を使います。

引数と標準入力はゲストから渡り、出力はゲストに表示されます。標準入力が端末でなければ、ゲストのコマンドは要求を送る前にそれを最後まで読みます。バックグラウンドジョブやパイプを開いたままにするツールなど、標準入力が閉じない場所では `</dev/null` を付けます。通常はメインスクリプトの終了ステータスがゲスト側のコマンドに返ります。ホストが要求を拒否した場合は 255 です。

ホストで `omvm action list NAME` を実行すると、VM `NAME` で実行中のアクションの ID と名前が1件ずつ表示されます。`omvm action cancel NAME ID` で、そのアクションのキャンセルを要求します。コマンドは要求が受け付けられると、アクションの終了を待たずに戻ります。同時に実行できるアクションは VM ごとに4つまでです。上限に達すると新しい実行要求は拒否されますが、一覧表示とキャンセルはできます。

ゲストで Ctrl-C を押すと、実行中のアクションがキャンセルされ、ゲスト側のコマンドは 130 で終了します。ホストからのキャンセルでも、アクションがすでに終了していなければゲストに 130 が返ります。既定では実行期限はありません。`omvm create` 時、または VM 停止中に `omvm update` の `--action-timeout SECONDS` で、VM ごとの実行期限を保存できます。期限切れでは 124 を返し、`0` を指定すると期限が無効になります。

アクションは個別のプロセスグループで実行されます。メインスクリプトが終了すると、同じグループに残ったプロセスはすぐに強制終了されます。メインスクリプトの終了ステータスは変わりません。キャンセル、タイムアウト、VM 終了時はグループに `SIGTERM` を送り、約 250 ミリ秒後に `SIGKILL` を送ります。`omvm stop` と `omvm delete` はアクションの後処理を待ちません。`&` や `nohup` だけでは同じグループに残ります。VM の削除後もデーモンを動かすには、新しいセッションで起動し、標準入力、標準出力、標準エラー出力を切り離してください。新しいセッションで起動する例は [recipes.md](recipes.md#ゲストから-vm-を停止する) にあります。

スクリプト実行時の環境変数には、次の値が設定されます。`OMVM_GIT_*` は Git リポジトリ内でだけ設定されます。

| 変数 | 値 |
| --- | --- |
| `OMVM_VM` | VM 名 |
| `OMVM_PWD`、`OMVM_UID`、`OMVM_GID` | 呼び出し元のカレントディレクトリ、UID、GID |
| `OMVM_GIT_ROOT` | リポジトリのルート |
| `OMVM_GIT_BRANCH`、`OMVM_GIT_HEAD` | 現在のブランチ名、HEAD のコミット ID |
| `OMVM_GIT_REMOTE`、`OMVM_GIT_REMOTE_URL` | 現在のブランチの upstream のリモート（なければ `origin`）の名前と URL |

2行目に `# Usage: ARG...` の形式で引数を、3行目に `# SUMMARY` の形式で概要を書きます。`omvm-action` を引数なしで実行すると、ホストアクションの名前とともに一覧します。

```sh
#!/bin/sh
# Usage: --title TITLE (--body BODY | --body-file -) [--draft]
# Opens a PR from the current branch to main.
```

```sh
# ゲストで実行
$ omvm-action
gopen
    Opens the current repository on GitHub.
main-pr --title TITLE (--body BODY | --body-file -) [--draft]
    Opens a PR from the current branch to main.
```

ホストアクションのコマンドと一覧は VM の起動時に作られます。ゲストの同名のコマンドや、起動後に追加したホストアクションは `omvm-action NAME [ARG...]` で呼べます。

ゲスト内のどのプロセスもホストアクションを呼べ、`OMVM_VM` 以外の `OMVM_*` の値も設定できます。

## イメージ

`image create` で VM をイメージに保存し、`create --image IMAGE` で新しい VM の土台にできます。明示的に指定しない場合は、`default` という名前のイメージがあれば使います。`default` がなければ、または `--no-image` を付ければ、Ubuntu ベースから作成します。`init.sh` やベースを更新しても、保存済みのイメージには反映されません。

イメージを使う場合、`create --overlay` はコピーしたオーバーレイをリサイズします。リサイズに失敗した場合、VM は作成されません。

保存される内容は [filesystem.md](filesystem.md#イメージ) を参照してください。

## OAuth の localhost コールバック

1. VM 内で CLI のログインを開始し、コールバックを待っている状態にします。認証 URL の `redirect_uri` でポートを確認します。
2. ホストの別の端末で、確認したポートを指定して `omvm forward myvm 49152` のように実行します。転送中はコマンドが前面に残ります。
3. ホストのブラウザで CLI が表示した認証 URL をそのまま開きます。ログインが終わったら、転送側の端末で Ctrl-C を押します。

`forward` はホストの `127.0.0.1` からゲストの同じポートへ一時的に転送します。VM の再起動や `-p` の設定は不要です。

Claude Code でこれを行うスクリプトは [recipes.md](recipes.md#vm-内の-claude-code-のログインにホストのブラウザを利用する) にあります。

## トラブルシュート

- 起動時のワーカーのエラーは標準エラー出力に表示されます。起動ログ全体は `<状態ディレクトリ>/<VM名>/console.log` で確認できます。
- macOS で `VmSetup(VmCreate)` が出る場合は、`codesign -d --entitlements - --xml "$(command -v omvm)"` で `com.apple.security.hypervisor` を、`sysctl -n kern.hv_support` で `1` を確認します。
- `create` が途中で失敗した VM は、`omvm start <VM名>` で再試行するか `omvm delete <VM名> -f` で削除します。
- 設定が壊れた VM は `omvm list` に `broken` と出ます。`omvm delete <VM名> -f` で削除できます。
- sshd などを壊して起動できなくなった VM は `omvm start <VM名> --rescue` で起動し、`omvm ssh <VM名>` から `/rescue` を直します（例: `sudo chroot /rescue apt-get install --reinstall openssh-server`）。`/` への変更は破棄され、SSH エージェント、ホストアクション、プライベートネットワークは使えません。`omvm stop` してから通常どおり `start` します。
- `run` の途中で SSH が切れる場合は、メモリ不足の可能性があります。`omvm update myvm --mem 3G` などでメモリを増やします。
- `omvm stop` が終わらない場合は `omvm stop <VM名> -f` で強制終了します。
- `omvm` をアップデートしても、起動中の VM は `omvm stop` と `omvm start` で再起動するまで起動したリリースのまま動きます。
