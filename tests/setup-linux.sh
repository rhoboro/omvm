#!/bin/sh
# Usage (in a --nested guest): sh omvm/tests/setup-linux.sh
# Installs libkrun, libkrunfw, and the other host tools, then builds omvm from
# the source tree this script is in, so tests/e2e.sh can run on Linux.
set -eu
src=$(cd "$(dirname "$0")/.." && pwd)
[ -c /dev/kvm ] || { echo '/dev/kvm is missing; create the VM with --nested on a supported host' >&2; exit 1; }
LIBKRUNFW=6.1.1
LIBKRUN=2.0.0
LIBKRUN_SHA=8c9537beca68a4877122781fc7844e48449bd23007d01a1809f1fd08270da128
case "$(uname -m)" in
    x86_64) LIBKRUNFW_SHA=bbe49a97488feeda3fbec9fed5cac2193ee022e352ab2745f709ed64d5d622db ;;
    aarch64) LIBKRUNFW_SHA=025c0b6459acaa2d737193e075dbab98f33051b3e269168dc689560904439e17 ;;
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
if [ ! -e "/usr/lib/libkrun.so.$LIBKRUN" ] || [ ! -e /usr/lib/libkrun_init.so.0 ]; then
    # libkrun builds its guest init for musl.
    rustup target add "$(uname -m)-unknown-linux-musl"
    fetch "https://github.com/libkrun/libkrun/archive/refs/tags/v$LIBKRUN.tar.gz" "$build/libkrun.tar.gz" "$LIBKRUN_SHA"
    tar -xzf "$build/libkrun.tar.gz" -C "$build"
    make -C "$build/libkrun-$LIBKRUN" BLK=1 NET=1
    sudo make -C "$build/libkrun-$LIBKRUN" BLK=1 NET=1 PREFIX=/usr LIBDIR_Linux=lib install
fi
sudo ldconfig
cd "$src"
cargo build --release
echo "omvm: $src/target/release/omvm"
