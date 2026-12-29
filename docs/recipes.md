# Recipes

English | [日本語](ja/recipes.md)

## Guest scripts

Examples of [guest scripts](usage.md#guest-scripts).

### Clone a repository

In this example, save it as `~/.config/omvm/scripts/clone.sh` on the host. `org/repo` becomes `git@github.com:org/repo.git`. Without `DIR`, it clones into `~/apps/`.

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
# On the host
omvm run myvm clone org/repo
```

### Install Docker

In this example, save it as `~/.config/omvm/scripts/docker.sh` on the host. It stores data in `/storage` and starts the daemons whenever the VM starts, using [start and stop hooks](usage.md#start-and-stop-hooks). `docker` works without `sudo` after you log in again.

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
# On the host
omvm run myvm docker
```

## Host actions

Examples of [host actions](usage.md#host-actions).

### Open the GitHub repository in a browser

This host action opens the guest's current repository in a browser. In this example, save it as `~/.config/omvm/actions/gopen` on the host and make it executable.

```sh
#!/bin/sh
# Usage:
# Opens the current repository on GitHub.
set -e
repo=$(printf '%s\n' "$OMVM_GIT_REMOTE_URL" | sed -E 's#^(git@|https://)github.com[:/]##; s#\.git$##')
exec gh browse --repo "$repo"
```

```sh
# In the guest
~$ gopen
```

### Open a pull request to main from the guest

This host action opens a pull request from the guest's current branch to main with the host's `gh`. In this example, save it as `~/.config/omvm/actions/main-pr` on the host and make it executable. List the target repositories in `ALLOW_REPOS`.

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

It takes only `--title`, `--body`, `--body-file -`, and `--draft`.

```sh
# In the guest
~$ main-pr --title 'Fix typo' --body-file - < body.md
```

### Open a guest port in the host's browser

This host action forwards a port, such as a development server's, from the guest and opens it in the host's browser. In this example, save it as `~/.config/omvm/actions/preview` on the host and make it executable.

```sh
#!/bin/sh
# Usage: PORT
# Forwards PORT to the VM and opens it in the host's browser.
set -eu
python3 -c 'import subprocess as s, sys; s.Popen(sys.argv[1:], start_new_session=True, stdin=s.DEVNULL, stdout=s.DEVNULL, stderr=s.DEVNULL)' omvm forward "$OMVM_VM" "$1"
until nc -z 127.0.0.1 "$1" 2>/dev/null; do sleep 0.1; done
open "http://localhost:$1"
```

It starts `omvm forward` in a new session so that it remains after the action exits. The forwarding ends when the VM stops.

```sh
# In the guest
~$ preview 5173
```

### Stop the VM from the guest

The guest has no `poweroff` or `shutdown`. Instead, the host action `poweroff` stops the VM it is called from. In this example, save it as `~/.config/omvm/actions/poweroff` on the host and make it executable.

```sh
#!/bin/sh
# Usage:
# Stops this VM.
set -eu
python3 -c 'import subprocess as s, sys; s.Popen(sys.argv[1:], start_new_session=True, stdin=s.DEVNULL, stdout=s.DEVNULL, stderr=s.DEVNULL)' omvm stop "$OMVM_VM"
```

When the VM exits, the action's process group receives `SIGTERM`, so the action starts `omvm stop` in a new session. Without that, `omvm stop` is killed while it waits for the stop to finish.

```sh
# In the guest
~$ poweroff
```

## OAuth localhost callbacks

Examples of [OAuth localhost callbacks](usage.md#oauth-localhost-callbacks).

### Use the host's browser to log in to Claude Code in a VM

This script automates logging in to Claude Code. In this example, save it as `~/.local/bin/omvm-claude-login` on the host and make it executable. Run it once per VM.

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

It takes the URL that `claude auth login` passes to `BROWSER`, forwards the `redirect_uri` port with `omvm forward`, and opens the URL with `open`. It finds the guest's `claude` command with an interactive shell.

```bash
# On the host
# myvm is a VM with the claude command installed
omvm-claude-login myvm
```
