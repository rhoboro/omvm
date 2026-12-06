# Recipes

English | [日本語](ja/recipes.md)

## Use the host's browser to log in to Claude Code in a VM

This script automates the [OAuth localhost callback](usage.md#oauth-localhost-callbacks) steps for Claude Code. In this example, save it as `~/.local/bin/omvm-claude-login` on the host and make it executable. Run it once per VM.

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

It takes the URL that `claude auth login` passes to `BROWSER`, forwards the `redirect_uri` port with `omvm forward`, and opens the URL with `open`. It finds the `claude` command in the guest with an interactive shell.

```bash
# On the host
# myvm is a VM with the claude command installed
omvm-claude-login myvm
```

## Open a guest port in the host's browser

This [host action](usage.md#host-actions) forwards a port, such as a development server's, from the guest and opens it in the host's browser. In this example, save it as `~/.config/omvm/actions/preview` on the host and make it executable.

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

## Stop the VM from the guest

The guest has no `poweroff` or `shutdown`. Instead, the [host action](usage.md#host-actions) `poweroff` stops the VM it is called from. In this example, save it as `~/.config/omvm/actions/poweroff` on the host and make it executable.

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
