# AGENTS.md

仕様は [README.md](README.md) と [docs/](docs/)、内部構造は [docs/omvm_internals/](docs/omvm_internals/README.md)、ビルド・テスト・方針は [docs/development.md](docs/development.md) にあります。日本語版は [README.ja.md](README.ja.md) と [docs/ja/](docs/ja/) です。

## E2E テスト

- 変更に関係するグループだけを実行します。全グループは頼まれたときだけ実行します。
- `base` 以外では `OMVM_E2E_BASE=$HOME/.local/share/omvm/.base` を付けます。`docker` と `scripts` では `OMVM_E2E_IMAGE=$HOME/.local/share/omvm/.images/e2e-tools` も付けます。このイメージがなければ、先に [docs/development.md](docs/development.md#e2e-tests) の手順で作ります。
- nested の VM の中は1コマンドずつ確認し、`omvm ssh` には `timeout 15` 程度を付けます。
- 開発が omvm 上で行われている場合は `git ls-files -z -co --exclude-standard | tar --null -T - -czf - | timeout 1800 mac e2e ssh` のように実行できないか確認する
- `mac` などのホストアクションには必ず `timeout` を付けます。使い方は `timeout 5 omvm-action` で確認します。

## ベンチマーク

- 計測の指示ごとに、最初と最後に `mac bench 0` を実行してベースとイメージを消します。その間の計測では同じものを使い回します。
- ベースやイメージの内容を変える変更を比べるときは、対象を切り替えるたびに `mac bench 0` を実行します。
- 計測は1つずつ実行します。

## 方針

- ユーザーは自分が何をしているか理解している大人として信頼します。扱うのは omvm 自身が原因の不具合だけです。ユーザーの操作や選択の結果は、守るコードや記述を加えず、課題、制約、レビューの指摘としても挙げません。例（ごく一部）：VM がある状態での `OMVM_HOME` の変更、一般的ではないファイルシステムの利用、`OMVM_HOME` 内の手動編集。
- ドキュメントには事実を短く書きます。安全指南や防御的なサンプルは書きません。
- コミットは指示されたときだけ行い、ファイルはパスを指定してステージします。stash や一時コミットは使いません。
