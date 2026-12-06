# レシピ

[English](../recipes.md) | 日本語

## VM 内の Claude Code のログインにホストのブラウザを利用する

Claude Code について、[OAuth の localhost コールバック](usage.md#oauth-の-localhost-コールバック)の手順を自動化するスクリプトです。この例ではホストの `~/.local/bin/omvm-claude-login` に保存し、実行権限を付けます。VM ごとに一度実行します。

```sh
#!/bin/sh
# Usage: omvm-claude-login VM
# Logs in to Claude Code in VM with the host's browser.
set -eu
vm=$1
tmp=$(mktemp -d)
trap 'kill ${login-} ${forward-} 2>/dev/null; rm -rf "$tmp"' EXIT
mkfifo "$tmp/url"

# The guest prints the URL claude passes to BROWSER on stdout, and claude's own output on stderr.
# It stops when the connection closes and its standard input ends.
exec 3<&0
ssh "$vm.omvm" '
  exec 3<&0
  { cat <&3; kill 0; } >/dev/null 2>&1 &
  set -eu
  claude=$(bash -ic "command -v claude" 2>/dev/null | tail -n 1)
  dir=$(mktemp -d)
  trap "rm -rf $dir" EXIT
  mkfifo "$dir/url"
  printf "#!/bin/sh\nprintf \"%%s\\\\n\" \"\$1\" >%s\n" "$dir/url" >"$dir/browser"
  chmod +x "$dir/browser"
  BROWSER=$dir/browser "$claude" auth login </dev/null >&2 &
  head -n 1 "$dir/url"
  wait $!
' <&3 >"$tmp/url" &
login=$!

read -r url <"$tmp/url"
case $url in
https://claude.com/cai/oauth/authorize\?*) ;;
*) echo "unexpected URL: $url" >&2; exit 1 ;;
esac
port=${url#*redirect_uri=http%3A%2F%2Flocalhost%3A}
port=${port%%%2F*}
omvm forward "$vm" "$port" &
forward=$!
open "$url"
wait "$login"
```

`claude auth login` が `BROWSER` に渡す URL を受け取り、`redirect_uri` のポートを `omvm forward` で転送して、`open` で URL を開きます。ゲストの `claude` コマンドは対話シェルで探します。

```bash
# ホストで実行
# myvm は claude コマンドがインストール済みの VM
omvm-claude-login myvm
```

## ゲストのポートをホストのブラウザで開く

ゲストの開発サーバーなどのポートを転送し、ホストのブラウザで開く[ホストアクション](usage.md#ホストアクション)です。この例ではホストの `~/.config/omvm/actions/preview` に保存し、実行権限を付けます。

```sh
#!/bin/sh
# Usage: PORT
# Forwards PORT to the VM and opens it in the host's browser.
set -eu
python3 -c 'import subprocess as s, sys; s.Popen(sys.argv[1:], start_new_session=True, stdin=s.DEVNULL, stdout=s.DEVNULL, stderr=s.DEVNULL)' omvm forward "$OMVM_VM" "$1"
until nc -z 127.0.0.1 "$1" 2>/dev/null; do sleep 0.1; done
open "http://localhost:$1"
```

`omvm forward` は新しいセッションで起動し、アクションの終了後も残します。転送は VM の停止で終わります。

```sh
# ゲストで実行
~$ preview 5173
```

## ゲストから VM を停止する

ゲストには `poweroff` や `shutdown` がありません。代わりに、自分の VM を停止する[ホストアクション](usage.md#ホストアクション) `poweroff` を用意します。この例ではホストの `~/.config/omvm/actions/poweroff` に保存し、実行権限を付けます。

```sh
#!/bin/sh
# Usage:
# Stops this VM.
set -eu
python3 -c 'import subprocess as s, sys; s.Popen(sys.argv[1:], start_new_session=True, stdin=s.DEVNULL, stdout=s.DEVNULL, stderr=s.DEVNULL)' omvm stop "$OMVM_VM"
```

VM が終了すると、アクションのプロセスグループには `SIGTERM` が送られます。そのため、`omvm stop` を新しいセッションで起動して切り離します。切り離さないと、`omvm stop` は停止の完了を待つ途中で止められます。

```sh
# ゲストで実行
~$ poweroff
```
