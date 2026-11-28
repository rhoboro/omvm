# One More VM

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/one-more-vm-readme-dark.png">
  <img alt="One More VM" src="docs/images/one-more-vm-readme-white.png">
</picture>

[English](README.md) | 日本語

ローカル開発用の小さな VM マネージャーです。Linux（KVM）と macOS（Hypervisor.framework、Apple Silicon）で Ubuntu の VM を起動します。

ホストの SSH エージェント（`SSH_AUTH_SOCK`）を利用して、ゲスト内の git や ssh の署名ができます。

## セットアップ

以下は macOS での例。詳細、Linuxの導入手順は [docs/ja/installation.md](docs/ja/installation.md) を参照してください。

```bash
brew install rhoboro/tap/omvm
omvm --version
```

## 利用例

```bash
# ゲストスクリプトのサンプルなどをコピー
mkdir -p ~/.config/omvm
cp -R config/. ~/.config/omvm/
# ベースを作成（省略すると最初の create で作成）
omvm init
# VM を作成し、~/.config/omvm/init.sh まで実行
omvm create myvm --ssh-agent --actions -p 8080:8080
omvm ssh myvm
# Docker のインストールと初期化
# ~/.config/omvm/scripts/docker.sh を実行
omvm run myvm docker

# ~/.config/omvm/init.sh まで実行した状態の default イメージを作成する
omvm image create myvm default
# default イメージが存在する場合は自動的に使われる
omvm create myvm2 --ssh-agent --actions -p 8081:8080
```

`~/.config/omvm/init.sh` は VM の作成後に一度だけ自動で実行されるスクリプトです。`init.sh` 実行済みの VM から `omvm image create myvm default` で `default` イメージを作成しておくと、次回の `omvm create` からそのイメージが自動で使われ、VM の作成にかかる時間が大幅に短くなります。

`~/.config/omvm/scripts/NAME.sh` は `omvm run` を使って VM 内で実行できます。詳細は [docs/ja/installation.md](docs/ja/installation.md#ゲストスクリプト) を参照してください。

`--actions` を付けた VM では、VM 内の `NAME` コマンドでホストの `~/.config/omvm/actions/NAME` を実行できます。詳細は [docs/ja/installation.md](docs/ja/installation.md#ホストアクション) を参照してください。

### 外部クライアント向けの SSH 設定

`~/.ssh/config` の先頭に `Include` を追加すると、`ssh <VM名>.omvm` のように SSH 接続できます。手順は [docs/ja/installation.md](docs/ja/installation.md#zed-と外部-ssh-クライアント) を参照してください。

## 実装しない機能

- Ubuntu 以外のディストリビューションへの対応
- ホストディレクトリのマウント
- 依存関係を増やす複雑な機能

## 開発

[docs/ja/development.md](docs/ja/development.md) を参照してください。

## アンインストール

```bash
omvm delete --all -f
rm -rf ~/.local/share/omvm
rm -rf ~/.config/omvm
brew uninstall omvm
brew autoremove
```

以下は手動で削除してください

- `~/.ssh/config` の `Include` 行
