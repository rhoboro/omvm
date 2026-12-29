# 開発

[English](../development.md) | 日本語

## ビルドとチェック

```sh
cargo build
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace
sh tests/guest_action.sh
```

`tests/guest_action.sh` は、スタブの `socat` でゲスト側のホストアクションクライアントを確認します。`cargo test --workspace` は Rust の単体テストと結合テストを実行します。

対応する Rust の最小バージョンは `Cargo.toml` の `rust-version` です。`cargo +<バージョン> clippy --workspace --all-targets` で確認します。

## E2E テスト

Bash、Git、Python 3 が必要です。

```sh
cargo build --release
OMVM_BIN=$PWD/target/release/omvm tests/e2e.sh [グループ...]
```

グループを省略すると `docker` 以外をすべて実行します。5 分を超えたステップは失敗とし、テスト用の VM を削除して終了します。

| グループ | 確認内容 |
| --- | --- |
| `base` | `omvm init` でのベース構築（外部ネットワークを使用） |
| `ssh` | SSH、エージェント転送、`exec`、`stats`、`cp`、`url` |
| `net` | TCP と UDP のポートマッピング（範囲指定を含む）、`forward` |
| `network` | プライベートネットワーク：名前、VM 間の TCP・UDP、起動中のゲストへの反映 |
| `docker` | Docker Compose（`OMVM_E2E_IMAGE` がなければ外部ネットワークを使用） |
| `image` | イメージ、`default` イメージ |
| `transfer` | `export`、`import` |
| `update` | リソースとポートの変更 |
| `scripts` | `run`、ホストアクション（`OMVM_E2E_IMAGE` がなければ外部ネットワークを使用） |
| `lifecycle` | `init.sh`、フック、壊れた VM の削除、レスキュー |
| `actions` | ホストアクションの取消、実行期限、VM 終了後の後片付け |

| 環境変数 | 用途 |
| --- | --- |
| `OMVM_E2E_DYLD_LIBRARY_PATH` | macOS のライブラリ検索パス |
| `OMVM_E2E_HTTP_PORT`、`OMVM_E2E_MOVED_HTTP_PORT` | Python 3 を使わずにポートを指定する |
| `OMVM_E2E_BASE` | ベースを構築せずにこのディレクトリ（例: `~/.local/share/omvm/.base`）を複製する。`base` グループを実行するときは使わない |
| `OMVM_E2E_IMAGE` | 共有 VM をこのイメージ（例: `~/.local/share/omvm/.images/e2e-tools`）から作る。Docker・`busybox-static`・Git が入っていれば、`docker` と `scripts` はダウンロードしない |

`OMVM_E2E_IMAGE` のイメージは次のように作ります。

```sh
export OMVM_CONFIG_DIR=$(mktemp -d)
cp -R tests/scripts "$OMVM_CONFIG_DIR/"
echo 'sudo apt-get update && sudo apt-get install -y --no-install-recommends busybox-static git' >"$OMVM_CONFIG_DIR/init.sh"
omvm create e2e-tools --no-image --mem 1536M --disk 1 --overlay 2
omvm run e2e-tools docker
omvm image create e2e-tools e2e-tools
omvm delete e2e-tools -f
```

macOS からは、`--nested` の VM の中で Linux 版の E2E テストを実行できます。`tests/setup-linux.sh` が libkrun などを導入し、ソースから `omvm` をビルドします。

```sh
omvm create linux --nested
git archive -o /tmp/omvm.tar --prefix=omvm/ HEAD
omvm cp /tmp/omvm.tar linux:/home/ubuntu/omvm.tar
echo 'tar xf omvm.tar' | omvm ssh linux
echo 'sh omvm/tests/setup-linux.sh' | omvm ssh linux
echo 'cd omvm && PATH="$HOME/.local/bin:$PATH" OMVM_BIN=$PWD/target/release/omvm tests/e2e.sh' | omvm ssh linux
```

## ベンチマーク

Python 3 が必要です。一時的な状態ディレクトリで各コマンドの所要時間を計り、中央値、最小値、最大値を ms で、日常的に使うコマンドから順に表示します。計測には[使い方](usage.md)と同じ構成の VM を使います。Docker 入りのイメージから `--ssh-agent`、`--actions`、ポート転送付きで作り、`omvm ssh` と `omvm exec` で接続して、ホストアクションも呼び出します。続けて、これらを使わない最小構成の VM も計測します。

```sh
cargo build --release
OMVM_BIN=$PWD/target/release/omvm tests/bench.py [回数]
```

回数の既定値は 20 です。ベースは `OMVM_BENCH_BASE`（既定値: `~/.local/share/omvm/.base`）から、イメージは `OMVM_BENCH_IMAGE`（既定値: `~/.local/share/omvm/.images/e2e-tools`。作り方は [E2E テスト](#e2e-テスト)）から複製します。

[performance.md](performance.md) の数値は、計測するバージョンで新しい状態ディレクトリにベースとイメージを作り、30回実行して計ります。採用した施策と採用しなかった施策も、ここに記録します。

```sh
cargo build --release
export PATH=$PWD/target/release:$PATH OMVM_HOME=$(mktemp -d)
omvm init
# E2E テストと同じ手順で e2e-tools イメージを作ってから:
OMVM_BIN=$PWD/target/release/omvm OMVM_BENCH_BASE=$OMVM_HOME/.base \
    OMVM_BENCH_IMAGE=$OMVM_HOME/.images/e2e-tools tests/bench.py 30
```

## 方針

- 新しいバージョンは以前のバージョンが書いたディスク上の状態を読めなければなりません。追加項目の既定値は従来の挙動に合わせます。他に互換性を保つ方法がない場合に限り `crates/omvm-sansio-model/src/lib.rs` の `FORMAT` を上げ、その場合は以前の形式を拒否します。1.0 になるまでは、移行処理を書きません。
- `omvm __proxy STATE CONFIG NAME`、`ctl.sock` での停止要求、`freeze.sock` での凍結のやり取り、`actctl.sock` の `list` と `cancel ID`、`lease` の1行目の PID は変えません。停止中の VM には起動したリリースの `ssh_config` が残り、起動中の VM はワーカーとゲストのブートストラップが起動したリリースのまま動くためです。
- [recipes.md](recipes.md) のスクリプトは一例です。スクリプトが暗黙に頼る独自関数や環境変数を `omvm` 側で用意しません。
- ドキュメントは英語版が基本です。変更するときは日本語版（`README.ja.md`、`docs/ja/`）も合わせて直します。
