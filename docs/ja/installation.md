# One More VM の導入

[English](../installation.md) | 日本語

## プラットフォーム

Linux・macOS ともに libkrun 2.x（`BLK=1 NET=1`）、同梱の libkrun_init（ABI 0）、libkrunfw 6.x が必要です。NAT は omvm が提供します。

### Linux

```sh
sudo apt install e2fsprogs
```

`/dev/kvm` の権限が足りない場合は `sudo usermod -aG kvm "$USER"` を実行し、ログインし直します。

対応パッケージがなければ、[libkrunfw 6.x](https://github.com/libkrun/libkrunfw/releases) を入れ、[libkrun v2.0.0](https://github.com/libkrun/libkrun/tree/v2.0.0) のソースから libkrun と libkrun_init をビルドします。

```sh
rustup target add "$(uname -m)-unknown-linux-musl"
make BLK=1 NET=1
sudo make BLK=1 NET=1 install
```

Ubuntu で libkrun と libkrunfw を入れ、ソースからビルドするまでの例は [tests/setup-linux.sh](../../tests/setup-linux.sh) を参照してください（E2E テスト用です）。

### macOS

Apple シリコン搭載の Mac と macOS 14.2 以降が必要です。Homebrew で `omvm` と依存をまとめて入れます。この場合、[ビルド](#ビルド)は不要です。

```sh
brew install rhoboro/tap/omvm
```

ソースからビルドする場合は依存だけを入れます。

```sh
brew install libkrun libkrunfw e2fsprogs
```

## ビルド

```sh
git clone https://github.com/rhoboro/omvm.git
cd omvm
cargo install --locked --path .
```

macOS では、`cargo build` と `cargo install` がバイナリに Hypervisor のエンタイトルメントを自動で署名します（`.cargo/config.toml` と `scripts/link-sign.sh` を参照）。Cargo はこの設定をカレントディレクトリから読むため、`cargo install --git` では署名されません。
