#!/bin/sh
# Usage (in a --nested guest): sh omvm/tests/setup-linux.sh
# Installs libkrun, libkrunfw, and the other host tools, then builds omvm from
# the source tree this script is in, so tests/e2e.sh can run on Linux.
set -eu
src=$(cd "$(dirname "$0")/.." && pwd)
[ -c /dev/kvm ] || { echo '/dev/kvm is missing; create the VM with --nested on a supported host' >&2; exit 1; }
LIBKRUNFW=5.6.4
LIBKRUN=1.19.8
LIBKRUN_SHA=8896c71117462f868f41d26efd157c3270091814eaab3af27ca70c6857a85eb2
case "$(uname -m)" in
    x86_64) LIBKRUNFW_SHA=25a5554137dcc11dd71246627264f67539154ee783aa8450acfa79139e802e64 ;;
    aarch64) LIBKRUNFW_SHA=c031d9b582b766b921701e2427c0feb318e63c38207796ef196b613f311de98e ;;
    *) echo 'unsupported architecture for libkrunfw' >&2; exit 1 ;;
esac
sudo apt-get update
sudo apt-get install -y --no-install-recommends build-essential curl ca-certificates libclang-dev e2fsprogs python3 openssh-client
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
# Ubuntu's Rust is older than omvm's rust-version.
if [ ! -x ~/.cargo/bin/cargo ]; then
    curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs -o "$build/rustup-init.sh"
    sh "$build/rustup-init.sh" -y -q
fi
# shellcheck disable=SC1090 # Created by rustup.
. ~/.cargo/env
sh "$src/scripts/install-gvproxy.sh" "$HOME/.local/bin"
# Downloads $1 to $2 and checks its SHA-256 $3.
fetch() {
    curl -fsSL --retry 2 "$1" -o "$2"
    printf '%s  %s\n' "$3" "$2" | sha256sum -c -
}
# Tarballs, not git clone: a user's init.sh may rewrite GitHub HTTPS to SSH.
# The release's library is built for glibc distributions such as Ubuntu.
if [ ! -e "/usr/lib/$(uname -m)-linux-gnu/libkrunfw.so.$LIBKRUNFW" ]; then
    fetch "https://github.com/libkrun/libkrunfw/releases/download/v$LIBKRUNFW/libkrunfw-$(uname -m).tgz" \
        "$build/libkrunfw.tgz" "$LIBKRUNFW_SHA"
    tar -xzf "$build/libkrunfw.tgz" -C "$build"
    # Copy only the library: extracting into /usr would hand /usr/lib to the archive's owner.
    sudo cp -P "$build"/lib/*/libkrunfw.so* "/usr/lib/$(uname -m)-linux-gnu/"
fi
if [ ! -e "/usr/lib/libkrun.so.$LIBKRUN" ]; then
    fetch "https://github.com/libkrun/libkrun/archive/refs/tags/v$LIBKRUN.tar.gz" "$build/libkrun.tar.gz" "$LIBKRUN_SHA"
    tar -xzf "$build/libkrun.tar.gz" -C "$build"
    make -C "$build/libkrun-$LIBKRUN" BLK=1 NET=1
    sudo make -C "$build/libkrun-$LIBKRUN" BLK=1 NET=1 PREFIX=/usr LIBDIR_Linux=lib install
fi
sudo ldconfig
cd "$src"
cargo build --release
echo "omvm: $src/target/release/omvm"
