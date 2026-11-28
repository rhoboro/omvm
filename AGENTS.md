# AGENTS.md

仕様は [README.md](README.md) と [docs/](docs/)、内部構造は [docs/implementation.md](docs/implementation.md)、ビルド・テスト・方針は [docs/development.md](docs/development.md) にあります。日本語版は [README.ja.md](README.ja.md) と [docs/ja/](docs/ja/) です。

## E2E テスト

- 変更に関係するグループだけを実行します。全グループは頼まれたときだけ実行します。
- `base` 以外では `OMVM_E2E_BASE=$HOME/.local/share/omvm/.base` を付けます。`docker` と `scripts` では `OMVM_E2E_IMAGE=$HOME/.local/share/omvm/.images/e2e-tools` も付けます。このイメージがなければ、先に [docs/development.md](docs/development.md#e2e-tests) の手順で作ります。
- nested の VM の中は1コマンドずつ確認し、`omvm ssh` には `timeout 15` 程度を付けます。

## 方針

- ドキュメントには事実を短く書きます。安全指南や防御的なサンプルは書きません。
- コミットは指示されたときだけ行い、ファイルはパスを指定してステージします。stash や一時コミットは使いません。
