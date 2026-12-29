# レシピ

[English](../recipes.md) | 日本語

## ゲストスクリプト

[ゲストスクリプト](usage.md#ゲストスクリプト)を活用した例です。

### リポジトリを clone する

この例ではホストの `~/.config/omvm/scripts/clone.sh` に保存します。`org/repo` は `git@github.com:org/repo.git` になります。`DIR` を省略すると `~/apps/` に clone します。

```sh
# Usage: omvm run NAME clone REPO [DIR]; REPO may be org/repo on GitHub.
if ! command -v git >/dev/null; then
    sudo apt-get update
    sudo apt-get install -y --no-install-recommends git ca-certificates
fi
repo=${1:?usage: omvm run NAME clone REPO [DIR]}
case $repo in
    *:* | /* | .*) ;;
    *) repo=git@github.com:$repo.git ;;
esac
if [ -n "${2:-}" ]; then
    git clone -- "$repo" "$2"
else
    # Keep relative repository paths valid after changing directories.
    case $repo in
        .*) repo=$PWD/$repo ;;
    esac
    mkdir -p "$HOME/apps"
    # shellcheck disable=SC2164 # omvm run sets -e.
    cd "$HOME/apps"
    git clone -- "$repo"
fi
```

```bash
# ホストで実行
omvm run myvm clone org/repo
```

### Docker をインストールする

この例ではホストの `~/.config/omvm/scripts/docker.sh` に保存します。データは `/storage` に置き、[起動・停止のフック](usage.md#起動停止のフック)で VM の起動時にデーモンを起動します。次回のログインから `sudo` なしで `docker` を使えます。

```sh
# Docker Engine from Docker's apt repository, as in its Ubuntu installation guide.
sudo apt-get update
sudo apt-get install -y --no-install-recommends ca-certificates curl
sudo install -m 0755 -d /etc/apt/keyrings
sudo curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc
sudo chmod a+r /etc/apt/keyrings/docker.asc
# shellcheck disable=SC1091 # Provided by the guest.
sudo tee /etc/apt/sources.list.d/docker.sources >/dev/null <<EOF
Types: deb
URIs: https://download.docker.com/linux/ubuntu
Suites: $(. /etc/os-release && echo "${UBUNTU_CODENAME:-$VERSION_CODENAME}")
Components: stable
Architectures: $(dpkg --print-architecture)
Signed-By: /etc/apt/keyrings/docker.asc
EOF
sudo apt-get update
# libkrunfw supports nftables instead of legacy iptables.
sudo apt-get install -y docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin nftables
# Docker's post-installation step: use Docker without sudo from the next login.
sudo usermod -aG docker "$USER"

# There is no systemd: omvm-init runs these hooks at start and stop.
sudo mkdir -p /etc/omvm/start.d /etc/omvm/stop.d
sudo tee /etc/omvm/start.d/docker >/dev/null <<'HOOK'
#!/bin/sh
set -eu
pidof dockerd >/dev/null && exit 0
mountpoint -q /storage || { echo '/storage not mounted' >&2; exit 1; }
mkdir -p /storage/docker /storage/containerd /var/lib/docker /var/lib/containerd
mountpoint -q /var/lib/docker || mount --bind /storage/docker /var/lib/docker
mountpoint -q /var/lib/containerd || mount --bind /storage/containerd /var/lib/containerd

echo 1 > /proc/sys/net/ipv4/ip_forward
# While stopping, dockerd checks on a containerd it started only once a second.
setsid containerd </dev/null >/tmp/containerd.log 2>&1 &
setsid flock -o /run/dockerd.lock dockerd --containerd=/run/containerd/containerd.sock \
    --firewall-backend=nftables </dev/null >/tmp/dockerd.log 2>&1 &
HOOK
sudo tee /etc/omvm/stop.d/docker >/dev/null <<'HOOK'
#!/bin/sh
# dockerd stops its containers on TERM; wait so they shut down cleanly.
pids=$(pidof dockerd) || exit 0
# shellcheck disable=SC2086 # One argument per PID.
kill -TERM $pids
if flock -w 12 /run/dockerd.lock true; then
    # A dockerd that an older start hook started holds no lock.
    for _ in $(seq 1 240); do
        pidof dockerd >/dev/null || exit 0
        sleep 0.05
    done
fi
echo 'dockerd did not stop within 12s' >&2
exit 1
HOOK
sudo chmod +x /etc/omvm/start.d/docker /etc/omvm/stop.d/docker
sudo /etc/omvm/start.d/docker

# Report a daemon that fails to come up right after installation. This session
# predates the docker group membership, hence sudo.
for _ in $(seq 1 45); do
    sudo docker info >/dev/null 2>&1 && exit 0
    pidof dockerd >/dev/null || break
    sleep 1
done
cat /tmp/containerd.log /tmp/dockerd.log >&2
exit 1
```

```bash
# ホストで実行
omvm run myvm docker
```

## ホストアクション

[ホストアクション](usage.md#ホストアクション)を活用した例です。

### GitHub のリポジトリをブラウザで開く

ゲストの現在のリポジトリをブラウザで開くホストアクションです。この例ではホストの `~/.config/omvm/actions/gopen` に保存し、実行権限を付けます。

```sh
#!/bin/sh
# Usage:
# Opens the current repository on GitHub.
set -e
repo=$(printf '%s\n' "$OMVM_GIT_REMOTE_URL" | sed -E 's#^(git@|https://)github.com[:/]##; s#\.git$##')
exec gh browse --repo "$repo"
```

```sh
# ゲストで実行
~$ gopen
```

### ゲストから main 向けの PR を作成する

ゲストの現在のブランチから main 向けの PR を、ホストの `gh` で作成するホストアクションです。この例ではホストの `~/.config/omvm/actions/main-pr` に保存し、実行権限を付けます。対象のリポジトリを `ALLOW_REPOS` に書きます。

```sh
#!/bin/sh
# Usage: --title TITLE (--body BODY | --body-file -) [--draft]
# Opens a PR from the current branch to main.
set -e
# Repositories (OWNER/REPO, space-separated) that may receive PRs. The guest sends the
# remote URL and branch, so they are checked here.
ALLOW_REPOS=''
# Only these options: others such as --base, --head, and --repo would override the
# ones below, and --body-file with a path would read a host file.
check() {
    while [ $# -gt 0 ]; do
        case $1 in
            --draft) shift; continue ;;
            --title | --body) [ $# -ge 2 ] || { echo "$1 needs a value" >&2; exit 1; } ;;
            --body-file) [ "${2:-}" = - ] || { echo '--body-file takes only -' >&2; exit 1; } ;;
            *) echo "unsupported argument: $1" >&2; exit 1 ;;
        esac
        shift 2
    done
}
check "$@"
repo=$(printf '%s\n' "$OMVM_GIT_REMOTE_URL" | sed -E 's#^(git@|https://)github.com[:/]##; s#\.git$##')
allowed=
for r in $ALLOW_REPOS; do
    [ "$r" = "$repo" ] && allowed=1
done
[ -n "$allowed" ] || { echo "repository not in ALLOW_REPOS of $0: $repo" >&2; exit 1; }
case $OMVM_GIT_BRANCH in
    '' | *:*) echo "unsupported branch: $OMVM_GIT_BRANCH" >&2; exit 1 ;;
esac
exec gh pr create --repo "$repo" --base main --head "$OMVM_GIT_BRANCH" "$@"
```

引数は `--title`、`--body`、`--body-file -`、`--draft` だけを受け付けます。

```sh
# ゲストで実行
~$ main-pr --title 'Fix typo' --body-file - < body.md
```

### ゲストのポートをホストのブラウザで開く

ゲストの開発サーバーなどのポートを転送し、ホストのブラウザで開くホストアクションです。この例ではホストの `~/.config/omvm/actions/preview` に保存し、実行権限を付けます。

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

### ゲストから VM を停止する

ゲストには `poweroff` や `shutdown` がありません。代わりに、自分の VM を停止するホストアクション `poweroff` を用意します。この例ではホストの `~/.config/omvm/actions/poweroff` に保存し、実行権限を付けます。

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

## OAuth の localhost コールバック

[OAuth の localhost コールバック](usage.md#oauth-の-localhost-コールバック)を活用した例です。

### VM 内の Claude Code のログインにホストのブラウザを利用する

この例は Claude Code のログイン手順を自動化するスクリプトです。ホストの `~/.local/bin/omvm-claude-login` に保存し、実行権限を付けます。VM ごとに一度実行します。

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
