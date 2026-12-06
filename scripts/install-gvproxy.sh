#!/bin/sh
# Install the pinned upstream gvproxy release without requiring root.
set -eu
version=0.9.1
case "$(uname -s)/$(uname -m)" in
    Linux/x86_64) asset=gvproxy-linux-amd64; sha=57130c0ca7f7d26e6980a8065afb097b7081bda81f866c87357b3eb614b8b4e3 ;;
    Linux/aarch64|Linux/arm64) asset=gvproxy-linux-arm64; sha=f5aa87a85f24d644b9533db705d874409d4ac4729e3d28e9f3c17928ab816300 ;;
    Darwin/arm64|Darwin/aarch64) asset=gvproxy-darwin; sha=25d14c07b1aa04a99ceca014be7fb723be045a8884320b59e5b14dbe58e1eff3 ;;
    *) echo "unsupported platform: $(uname -s)/$(uname -m)" >&2; exit 1 ;;
esac
dest=${1:-"${HOME}/.local/bin"}
mkdir -p "$dest"
tmp=$(mktemp "$dest/.gvproxy.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
url="https://github.com/containers/gvisor-tap-vsock/releases/download/v$version/$asset"
curl --proto '=https' --tlsv1.2 -fsSL --retry 2 "$url" -o "$tmp"
if command -v sha256sum >/dev/null 2>&1; then
    sum=$(sha256sum < "$tmp")
else
    sum=$(shasum -a 256 < "$tmp")
fi
[ "${sum%% *}" = "$sha" ] || { echo "gvproxy $version: SHA-256 mismatch" >&2; exit 1; }
chmod 755 "$tmp"
mv "$tmp" "$dest/gvproxy"
echo "Installed gvproxy $version to $dest/gvproxy"
