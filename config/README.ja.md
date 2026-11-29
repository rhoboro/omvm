# 設定のサンプル

[English](README.md) | 日本語

`~/.config/omvm/` に置くサンプルです。詳細は[ゲストスクリプト](../docs/ja/usage.md#ゲストスクリプト)と[ホストアクション](../docs/ja/usage.md#ホストアクション)を参照してください。

## `init.sh`

VM の作成後に一度だけ実行されるスクリプトです。

- `ca-certificates`、`curl`、`git` を入れる。
- GitHub の SSH ホスト鍵を `~/.ssh/known_hosts` に追加する。
- Git のユーザー名とメールアドレスの設定行（コメントアウト済み）がある。

## `scripts/`

`omvm run NAME SCRIPT [ARG...]` で実行できるスクリプトです。

| スクリプト | 概要 |
| --- | --- |
| `clone.sh REPO [DIR]` | リポジトリの clone |
| `mise.sh` | mise の導入 |
| `rust.sh` | Rust の導入 |
| `docker.sh` | Docker の導入 |

- `clone.sh`: `org/repo` は `git@github.com:org/repo.git` になる。`DIR` を省略すると `~/apps/` に clone する。
- `docker.sh`: データは `/storage` に置く。VM の起動時にデーモンも起動する。次回のログインから `sudo` なしで `docker` を使える。

## `actions/`

`--actions` を付けた VM 用のホストアクションです。ゲストでは `NAME` コマンドとして実行できます。

| アクション | 概要 |
| --- | --- |
| `gopen` | ブラウザで GitHub のリポジトリを開く |
| `main-pr` | main 向けの PR を作成 |

- `gopen`、`main-pr`: ホストの `gh` を使う。
- `main-pr`: 引数は `--title`、`--body`、`--body-file -`、`--draft` だけを受け付ける。
