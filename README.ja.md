# One More VM

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/one-more-vm-readme-dark.png">
  <img alt="One More VM" src="docs/images/one-more-vm-readme-white.png">
</picture>

[English](README.md) | 日本語

ローカル開発用の小さな VM マネージャーです。Linux（KVM）と macOS（Hypervisor.framework、Apple シリコン）で Ubuntu の VM を起動します。

## 特徴

- イメージ：初期化済み VM を保存でき、以降の VM 作成時間を短縮できます。
- SSH エージェントの転送：ホストの SSH エージェント（`SSH_AUTH_SOCK`）で VM 内の git や ssh の署名ができます。
- SSH は vsock 経由：VM ごとのポートの割り当てが不要です。
- SSH 接続で自動起動：停止中の VM も Zed などからの接続で起動します。
- ゲストスクリプト：作成後に一度だけ実行する処理や、`omvm run` でいつでも実行する処理を書けます。
- ホストアクション：gh など権限の大きなコマンドを VM 内の AI エージェントに渡さず、必要な処理だけをホストで実行できます。
- 入れ子仮想化：`--nested` を付けると、VM の中で KVM を使えます。
- プライベートネットワーク：同じホストの VM どうしが `db.omvm` のような名前で通信できます。

## セットアップ

macOS（Apple シリコン）では Homebrew でインストールできます。ソースからのビルド、Linux の導入手順は [docs/ja/installation.md](docs/ja/installation.md) を参照してください。

```bash
brew install rhoboro/tap/omvm
omvm --version
```

設定ディレクトリを作成し、[config/](config/) を参考に必要なファイルを置きます。空のままでも使えます。

```bash
mkdir -p ~/.config/omvm
```

```text
~/.config/omvm
├── init.sh    # VM の作成後に一度だけ実行される
├── scripts    # omvm run myvm docker のように VM 内で実行できる
│   ├── docker.sh
│   └── ...
└── actions    # --actions を付けた VM から呼び出すと、ホストで実行される
```

基本的な使い方は以下の流れになります。詳細は [docs/ja/usage.md](docs/ja/usage.md)、レシピは [docs/ja/recipes.md](docs/ja/recipes.md) を参照してください。

```bash
# VM を作成し、VM 内でコマンドを実行
omvm create myvm
omvm ssh myvm
~$ uname -a
Linux localhost 6.18.60 #1 SMP Mon Jun  1 16:28:39 CEST 2026 aarch64 GNU/Linux
~$ logout
Connection to myvm.omvm closed.

# VM の停止と削除
omvm stop myvm
omvm delete myvm
```

## 実装しない機能

- Ubuntu 以外のディストリビューションへの対応
- ホストディレクトリのマウント
- ホストネットワークへの参加
- 常駐の管理デーモンを必要とする機能
- 依存関係を増やす複雑な機能

## 開発

[docs/ja/development.md](docs/ja/development.md) を参照してください。

## アンインストール

```bash
omvm delete --all -f
rm -rf ~/.local/share/omvm
rm -rf ~/.config/omvm
brew uninstall omvm
brew autoremove   # 不要になった依存を削除
```

以下は手動で削除してください

- `~/.ssh/config` の `Include` 行
