# 実装の読み方

[English](../implementation.md) | 日本語

## libkrun と omvm の分担

VMM の本体は [libkrun](https://github.com/libkrun/libkrun) で、vCPU の実行（Linux は KVM、macOS は Hypervisor.framework）、ゲストメモリ、[virtio](https://www.kernel.org/doc/html/latest/virtio/) デバイスのエミュレーションを担う。ゲストのカーネルは [libkrunfw](https://github.com/libkrun/libkrunfw) に含まれる。omvm は libkrun に VM の構成を渡し、ディスク、ネットワーク、ゲストの起動スクリプト、ホストからの操作を用意する。

## 起動の流れ

```text
ホスト                                   ゲスト
omvm start
 └ runtime::start
    └ omvm __worker（vmm::worker）
       ├ libkrun に構成を渡す
       ├ ネットワーク（passt / libslirp）を始める
       └ krun_start_enter ──────────────→ libkrunfw のカーネル
                                           └ libkrun の init
                                              └ /omvm-init（起動用ルート上）
                                                 ├ ベースと overlay を重ねて新しいルートにする
                                                 └ /omvm-init services（新しいルート上）
                                                    ├ /storage、ネットワーク、start.d
                                                    └ sshd
 runtime::start が ssh.sock で SSH の応答を待つ
```

ゲストが電源を切ると、libkrun がワーカーのプロセスを終了する。ゲスト側の詳細は [filesystem.md](filesystem.md) にある。

## 用語

- virtio：仮想マシン向けのデバイスの規格。
- virtio-blk：ディスク。ホストのイメージファイルがゲストのブロックデバイスになる。
- virtio-fs：ホストのディレクトリの共有。起動用ルートに使う。
- virtio-net：ネットワークインターフェース。フレームは passt または libslirp に渡る。
- vsock：ホストとゲストを結ぶソケット。libkrun はゲストのポートをホストの Unix ソケットにつなぐ。
- user-mode NAT：ホストの通常のソケットでゲストの通信を中継する仕組み。root 権限や TAP デバイスが要らない。

ネットワークと vsock の経路は [network.md](network.md) にある。

## ソースコード

- `src/main.rs`：サブコマンドごとに `src/commands.rs` の対応する関数を呼ぶ。
- `src/args.rs`：CLI の引数を型付きのオプションに変換する。
- `src/commands.rs`：サブコマンドごとの処理。
- `src/config.rs` / `src/vm.rs`：前者は保存する設定、後者は VM の作成と状態ディレクトリを扱う。
- `src/lock.rs`：ライフサイクルロックと状態ディレクトリのロック（[ロックと排他制御](#ロックと排他制御)を参照）。
- `src/atomic_dir.rs`：VM・ベース・イメージのディレクトリを、作業用やゴミ箱用のディレクトリを経由して丸ごと作成・削除する。
- `src/name.rs`：VM・イメージ・スクリプト・アクションの名前を検証する。
- `src/base.rs`：ベース（Alpine minirootfs の起動用ルートと、OpenSSH・socat 入りの Ubuntu イメージ）を作る。空の ext4 を使い捨て VM（`omvm __build`）につなぎ、ゲストの root で書き込むので、ホストの OS によらず所有者が正しくなる。成功したときだけ `.base/` と差し替え、`create` はこれを複製する。
- `src/disk.rs`：イメージの作成、容量の取得、ストレージの差し替えを扱う。容量は設定に保存せず、イメージから読む。
- `src/ssh.rs`：ホストからの SSH 接続を扱う。生成した `ssh_config` だけを使い、`ProxyCommand`（`omvm __proxy`）で VM の `ssh.sock`（ゲストの vsock 22 番）に中継する。停止中の VM は `init.sh` なしで起動してから中継する。エディタなどの環境に `OMVM_CONFIG_DIR` がなくても済むよう、設定ディレクトリは `ProxyCommand` とワーカーの引数で渡す。
- `src/runtime.rs`：ワーカーの起動・停止を扱う。停止は SSH ではなく `ctl.sock` で外側の `omvm-init` に要求する。起動中の VM のイメージ保存では、`freeze.sock` で `overlay.img` を凍結してからコピーする。ワーカーが `lease` ロックを保持している間は起動中とみなす。VM ごとのライフサイクルロックは `src/lock.rs` にあり、CLI 操作間の競合を防ぐ。
- `src/vmm/`：VM を動かすワーカープロセス（`omvm __worker`）。`mod.rs` が起動手順の全体、`libkrun.rs` が libkrun の C API の安全なラッパー、`dl.rs` が共有ライブラリの読み込み。ホストのネットワークには、Linux では `passt.rs` の passt、macOS では `slirp.rs` の libslirp を使う。SSH エージェントの中継（vsock → `/run/ssh-agent.sock`）と start.d フックも `omvm-init` が起動時に始めるので、`start` は SSH が応答した時点で終わる。`action/` はゲストからのホストアクションの要求（vsock → `action.sock`）を受け、設定ディレクトリの `actions/NAME` を実行する。ゲストとホストがやり取りする内容は `action/protocol.rs` で定義する。
- `guest/`：ゲストの起動・停止。ワーカーが起動のたびにメモリから起動用ルートの `/omvm-init` として提供する。ディスクのラベル、ネットワーク、vsock のポートなどの値は Rust 側で定義し、ワーカーがスクリプトの先頭に変数として書き込む。`omvm-build` はベースを作る使い捨て VM で動く。`omvm-action` はホストアクションを呼ぶゲスト側のコマンドで、`--actions` の VM でワーカーが変数で `omvm-init` に渡す。
- `src/guest_script.rs`：ゲストスクリプト（SSH で渡すシェルスクリプト）を扱う。新しい VM で一度だけ設定ディレクトリの `init.sh` を実行する。`run` は `scripts/NAME.sh` を実行する。`config/` はその例。選んだスクリプトだけを渡すため、更新は既存の VM にも反映される。
- `src/image.rs`：保存したルートシステム（イメージ）を管理する。

### ソースコードを読む場合の順番

1. `src/vmm/mod.rs` の `run`：libkrun に渡す構成の全体。
2. `src/vmm/libkrun.rs`：各設定に対応する libkrun の関数。
3. `guest/omvm-init`：ゲスト側の起動。
4. `src/runtime.rs` の `start`：ワーカーの起動と SSH の待機。

ロック、イメージの保存（freeze）、ホストアクション、rescue は後回しでよい。

## ロックと排他制御

VM の変更は、VM ごとのライフサイクルロックで直列化する。`init.sh` の実行中はこれを解放して VM ディレクトリ自体をロックし、通常の `stop` を拒否する。`stop -f` と `delete -f` は `init.sh` を中断できる。`update` は引数を読み込んでからロックを取り、VM の停止を確認して変更を適用する。ディスクは1つずつ作業コピー上で検査・変換し、成功後に元のイメージと差し替える。複数ディスクの変更では、後続の処理が失敗すると先に完了した変更は保持される。CPU・メモリ・ポート・SSH エージェントの設定はディスク変更後に別途保存するため、その保存に失敗しても完了済みのディスク変更は戻らない。ディスクだけを変更する場合は設定を書き換えない。

VM 間で共有する状態（ベースとイメージ）は、状態ディレクトリのロック1つで排他制御する。`create` のディスク準備、イメージの保存・削除がこれを取るので、コピー中のイメージは削除されない。
