# One More VM の導入

[English](../installation.md) | 日本語

## プラットフォーム

Linux・macOS ともに libkrun は 1.19.8 以降の 1.x に対応し、gvproxy 0.9.1 が必要です。Homebrew の formula は gvproxy も入れます。それ以外では、このリポジトリを clone して `~/.local/bin` に入れます。root 権限は要りません。

```sh
sh scripts/install-gvproxy.sh
```

omvm は gvproxy を `~/.local/bin`、macOS では `/opt/homebrew/opt/omvm/libexec`、`PATH` の順に探します。

### Linux

```sh
sudo apt install e2fsprogs
```

`/dev/kvm` の権限が足りない場合は `sudo usermod -aG kvm "$USER"` を実行し、ログインし直します。

libkrun の対応バージョンのパッケージがなければ、[タグ `v1.19.8` のソース](https://github.com/libkrun/libkrun/tree/v1.19.8)から `make BLK=1 NET=1 && sudo make BLK=1 NET=1 install` で入れます。libkrunfw は[リリース](https://github.com/libkrun/libkrunfw/releases/latest)から取得します。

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
