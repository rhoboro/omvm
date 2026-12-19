# One More VM

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/one-more-vm-readme-dark.png">
  <img alt="One More VM" src="docs/images/one-more-vm-readme-white.png">
</picture>

[English](README.md) | 日本語

One More VM（omvm）はローカル開発用の小さな VM マネージャーです。Linux（KVM）と macOS（Hypervisor.framework、Apple シリコン）で Ubuntu の VM を起動します。

AI エージェントが力を発揮するには、必要なツールを自分でインストールし、設定を変えられる環境が必要です。omvm を使うと、AI エージェントにその自由を与えながら、`gh` など強い権限が必要なツールの利用を制限できます。

## 特徴

- イメージ：初期化済み VM を保存でき、以降の VM 作成時間を短縮できます。
- SSH エージェントの転送：ホストの SSH エージェント（`SSH_AUTH_SOCK`）で VM 内の Git や ssh の署名ができます。
- SSH は vsock 経由：VM ごとのポートの割り当てが不要です。
- SSH 接続で自動起動：停止中の VM も Zed などからの接続で起動します。
- ゲストスクリプト：作成後に一度だけ実行する処理や、`omvm run` でいつでも実行する処理を書けます。
- ホストアクション：`gh` など権限の大きなコマンドを VM 内の AI エージェントに渡さず、必要な処理だけをホストで実行できます。
- 入れ子仮想化：`--nested` を付けると、VM の中で KVM を使えます。
- プライベートネットワーク：同じホストの VM どうしが `db.omvm` のような名前で通信できます。

## セットアップ

macOS（Apple シリコン）では Homebrew でインストールできます。ソースからのビルド、Linux での導入手順は [docs/ja/installation.md](docs/ja/installation.md) を参照してください。

```bash
brew install rhoboro/tap/omvm
omvm --version
```

基本的な使い方は以下の流れになります。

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

`~/.ssh/config` の最初に次の行を追加すると、`ssh <VM名>.omvm` コマンドや Zed などの SSH クライアントからも接続できるようになります。

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

### カスタマイズ

設定ディレクトリ `~/.config/omvm` にファイルを置いて、VM の初期設定や VM で使うコマンドを追加できます。

- `init.sh`：VM の作成後に一度だけ VM 内で実行されます。
- ゲストスクリプト：`scripts/` のスクリプトを `omvm run myvm docker` のように VM 内で実行します。
- ホストアクション：`--actions` を付けた VM から `actions/` のスクリプトを呼び出し、ホストで実行します。

```text
~/.config/omvm
├── init.sh
├── scripts
│   ├── docker.sh
│   └── ...
└── actions
    ├── poweroff
    └── ...
```

詳細は [docs/ja/usage.md](docs/ja/usage.md)、レシピは [docs/ja/recipes.md](docs/ja/recipes.md) を参照してください。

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
brew autoremove
```

以下は手動で削除してください。

- `~/.ssh/config` の `Include` 行
