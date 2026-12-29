# Installing One More VM

English | [日本語](ja/installation.md)

## Platforms

Linux and macOS require libkrun 2.x (`BLK=1 NET=1`), its companion libkrun_init (ABI 0), and libkrunfw 6.x. omvm provides NAT.

### Linux

```sh
sudo apt install e2fsprogs
```

If you lack permission for `/dev/kvm`, run `sudo usermod -aG kvm "$USER"` and log in again.

If your distribution has no suitable packages, install [libkrunfw 6.x](https://github.com/libkrun/libkrunfw/releases) and build both libkrun and libkrun_init from the [libkrun v2.0.0 source tree](https://github.com/libkrun/libkrun/tree/v2.0.0).

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
make BLK=1 NET=1
sudo make BLK=1 NET=1 install
```

For an example that installs libkrun and libkrunfw on Ubuntu and builds from source, see [tests/setup-linux.sh](../tests/setup-linux.sh) (written for the E2E tests).

### macOS

Requires macOS 14.2 or later on Apple silicon. Homebrew installs `omvm` and its dependencies, so you can skip [Build](#build).

```sh
brew install rhoboro/tap/omvm
```

To build from source, install only the dependencies.

```sh
brew install libkrun libkrunfw e2fsprogs
```

## Build

```sh
git clone https://github.com/rhoboro/omvm.git
cd omvm
cargo install --locked --path .
```

On macOS, `cargo build` and `cargo install` sign the binary with the Hypervisor entitlement automatically (see `.cargo/config.toml` and `scripts/link-sign.sh`). Cargo reads that config from the current directory, so `cargo install --git` builds an unsigned binary.
