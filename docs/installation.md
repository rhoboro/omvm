# Installing One More VM

English | [日本語](ja/installation.md)

## Platforms

On both Linux and macOS, libkrun 1.19.8 or a later 1.x with libkrunfw 5.x is supported. NAT is provided by omvm; no separate NAT executable is required.

### Linux

```sh
sudo apt install e2fsprogs
```

If you lack permission for `/dev/kvm`, run `sudo usermod -aG kvm "$USER"` and log in again.

If no package provides a supported libkrun, build it from the [`v1.19.8` tag](https://github.com/libkrun/libkrun/tree/v1.19.8) with `make BLK=1 NET=1 && sudo make BLK=1 NET=1 install`. Get libkrunfw from its [`v5.6.4` release](https://github.com/libkrun/libkrunfw/releases/tag/v5.6.4).

For an example that installs libkrun and libkrunfw on Ubuntu and builds from source, see [tests/setup-linux.sh](../tests/setup-linux.sh) (written for the E2E tests).

### macOS

Requires macOS 14.2 or later on Apple silicon. Homebrew installs `omvm` and its dependencies, so you can skip [Build](#build).

```sh
brew install rhoboro/tap/omvm
```

To build from source, install only the dependencies.

```sh
brew install rhoboro/tap/libkrun@1 rhoboro/tap/libkrunfw@5 e2fsprogs
```

## Build

```sh
git clone https://github.com/rhoboro/omvm.git
cd omvm
cargo install --locked --path .
```

On macOS, `cargo build` and `cargo install` sign the binary with the Hypervisor entitlement automatically (see `.cargo/config.toml` and `scripts/link-sign.sh`). Cargo reads that config from the current directory, so `cargo install --git` builds an unsigned binary.
