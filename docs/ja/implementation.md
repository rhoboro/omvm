# 実装の読み方

[English](../implementation.md) | 日本語

## libkrun と omvm の分担

VMM の本体は [libkrun](https://github.com/libkrun/libkrun) で、vCPU の実行（Linux は KVM、macOS は Hypervisor.framework）、ゲストメモリ、[virtio](https://www.kernel.org/doc/html/latest/virtio/) デバイスのエミュレーションを担います。ゲストのカーネルは [libkrunfw](https://github.com/libkrun/libkrunfw) に含まれます。omvm は libkrun に VM の構成を渡し、ディスク、ネットワーク、ゲストの起動スクリプト、ホストからの操作を用意します。

## 起動の流れ

```text
ホスト                                   ゲスト
omvm start
 └ lifecycle::start
    └ omvm __worker（vmm::worker）
       ├ libkrun に構成を渡す
       ├ ネットワーク（NAT 子プロセス、プライベートネットワーク）を始める
       └ krun_vmm_run_and_exit ─────────→ libkrunfw のカーネル
                                           └ libkrun の init
                                              └ /omvm-init（起動用ルート上）
                                                 ├ ディスクをマウントし、ネットワークを設定する
                                                 ├ ベースと overlay を重ねて新しいルートにする
                                                 └ /omvm-init services（新しいルート上、必要なときだけ）
                                                    ├ /etc/hosts、SSH エージェントの中継、start.d
                                                    └ sshd（services なしでは直接起動）
 lifecycle::start が ssh.sock で SSH の応答を待つ
```

ゲストが電源を切ると、libkrun がワーカーのプロセスを終了します。ゲスト側の詳細は [filesystem.md](filesystem.md) を参照してください。

## 用語

- virtio：仮想マシン向けのデバイスの規格です。
- virtio-blk：ディスクです。ホストのイメージファイルがゲストのブロックデバイスになります。
- virtio-fs：ホストのディレクトリの共有です。起動用ルートに使います。
- virtio-net：ネットワークインターフェースです。NAT 用のフレームは `omvm __nat` 子プロセスに渡ります。
- vsock：ホストとゲストを結ぶソケットです。libkrun はゲストのポートをホストの Unix ソケットにつなぎます。
- user-mode NAT：ホストの通常のソケットでゲストの通信を中継する仕組みです。root 権限や TAP デバイスが要りません。

ネットワークと vsock の経路は [network.md](network.md) を参照してください。

## ソースコード

omvm は複数のプロセスで動きます。CLI、起動中の VM ごとのワーカー（`omvm __worker`）、SSH プロキシ（停止中の VM を起動する `omvm __proxy` と、CLI が起動中のゲストで `init.sh` を実行したり、ゲストを更新したりするときの `omvm __ssh_relay`）、実行中のホストアクションごとの補助プロセス（`omvm __action_monitor`）、ベースを作る使い捨て VM（`omvm __build`）です。

### CLI

- `src/main.rs`：サブコマンドごとに `src/commands.rs` の対応する関数を呼びます。内部プロセスの入口もここにあります。
- `src/args.rs`：CLI の引数を型付きのオプションに変換します。
- `src/commands.rs`：VM・イメージ・ネットワークの操作とロックの取得順を管理します。
- `src/commands/display.rs`：VM の設定や一覧、ネットワーク情報を表示します。
- `src/commands/remote.rs`：SSH 経由の操作と `ProxyCommand` を扱います。
- `src/usage.rs`：`omvm --help` の本文を定義し、そこからコマンド名とオプションを取り出します。
- `src/completion.rs`：シェル補完の候補を返します。VM・イメージ・ネットワーク名は状態ディレクトリから読み、ディレクトリの作成やロックはしません。

### ディスク上の状態

- `crates/omvm-sansio-model/`：VM 設定、名前の検証、ポート割り当て、プライベートネットワークのアドレスとホスト名を扱います。
- `src/vm.rs`：VM の作成と状態ディレクトリを扱います。
- `src/disk.rs`：イメージの作成、容量の取得、ストレージの差し替えを扱います。容量は設定に保存せず、イメージから読みます。
- `src/base.rs`：ベース（Alpine minirootfs の起動用ルートと、OpenSSH・socat 入りの Ubuntu イメージ）を作ります。空の ext4 を使い捨て VM（`omvm __build`）につなぎ、ゲストの root で書き込むので、ホストの OS によらず所有者が正しくなります。成功したときだけ `.base/` と差し替え、`create` はこれを複製します。
  旧ベースを退避してから新しいベースを公開します。途中で中断した場合は、次にベースを使う操作で旧ベースを復元します。
- `src/image.rs`：保存したルートシステム（イメージ）を管理します。
- `src/transfer.rs`：VM を tar.gz として標準出力に書き出し、標準入力から取り込みます。
- `src/file.rs`：複数のモジュールが使うファイル操作です。リネームによるファイルの置き換えなどです。
- `src/atomic_dir.rs`：VM・ベース・イメージのディレクトリを、作業用やゴミ箱用のディレクトリを経由して丸ごと作成・削除します。
- `src/lock.rs`：ライフサイクルロックと状態ディレクトリのロックです（[ロックと排他制御](#ロックと排他制御)を参照）。
- `src/name.rs`：ディレクトリから有効な名前を列挙し、`omvm-sansio-model` の名前検証関数を再エクスポートします。
- `src/network/`：プライベートネットワークです。`mod.rs` は状態ディレクトリのロックの下で `networks.conf` を更新します。`sync.rs` は変更後に起動中のゲストの `/etc/hosts` を更新します。

### VM の実行

- `src/lifecycle/`：ホストからワーカーを起動・停止します。停止は SSH ではなく `ctl.sock` で外側の `omvm-init` に要求します。起動中の VM のイメージ保存では、`freeze.sock` で `overlay.img` を凍結してからコピーします。ワーカーが `lease` ロックを保持している間は起動中とみなします。`binary.rs` はワーカーとアクションの補助プロセスが実行する `omvm` を `$OMVM_HOME/.bin/` にハードリンクまたはコピーするので、インストールされたバイナリを差し替えても起動中の VM に影響しません。
- `src/vmm/`：VM を動かすワーカープロセス（`omvm __worker`）です。`mod.rs` に起動手順の全体とワーカーを起動するコマンドがあります。NAT モジュールはゲストの NAT を担う `omvm __nat` 子プロセスを設定して起動します。`lan.rs` はプライベートネットワークの NIC を追加し、ワーカー間でフレームを転送します（[network.md](network.md#プライベートネットワーク)を参照）。SSH エージェントの中継（vsock → `/run/ssh-agent.sock`）と start.d フックも `omvm-init` が起動時に始めるので、`start` は SSH が応答した時点で終わります。ワーカーが `SIGTERM` を受けると `ctl.sock` と同じ停止を要求するので、ゲストはページキャッシュを書き戻してから電源を切ります。macOS では、「アプリのバックグラウンドアクティビティ」でオフのアプリを終了すると、そのアプリの SSH 接続から起動したワーカーに `loginwindow` がこのシグナルを送ります。
- `crates/omvm-libkrun/`：libkrun の C API の安全なラッパーです。`dl.rs` が共有ライブラリを読み込みます。
- `crates/omvm-nat/`：`omvm __nat` 子プロセスが動かすゲストの IPv4 NAT です。フレームが中をどう通るかは `lib.rs` に書いてあります。
- `crates/omvm-sansio-netstack/`：I/O を行わず、パケットの読み書き、IPv4 の再構築、TCP の状態管理、DNS メッセージとキャッシュを扱います。
- `crates/omvm-pin/`：強制停止でシグナルを送るワーカーへのハンドルです（[ロックと排他制御](#ロックと排他制御)を参照）。
- `guest/`：ゲストの起動・停止を担います。ワーカーが起動のたびにメモリから起動用ルートの `/omvm-init` として提供します。ディスクのラベル、ネットワーク、vsock のポートなどの値は Rust 側で定義し、ワーカーがスクリプトの先頭に変数として書き込みます。`omvm-build` はベースを作る使い捨て VM で動きます。`omvm-action` はホストアクションを呼ぶゲスト側のコマンドで、`--actions` の VM でワーカーが変数で `omvm-init` に渡します。`omvm-hosts` はプライベートネットワークの名前を `/etc/hosts` に書くスクリプトで、起動時は `omvm-init` が、変更時は CLI が SSH 経由で実行します。`omvm-stats` はリソース使用量を表示するスクリプトで、`omvm stats` が SSH 経由で実行します。
- `src/guest.rs`：`guest/` のスクリプトを埋め込み、ホストとスクリプトの間の取り決めを定義します。変数名、`ctl.sock` と `freeze.sock` での応答、ホストが読むコンソールの行です。ゲストのシェルに渡す語のクォートと、ゲストの出力をホストの端末に表示できる形にする処理もここにあります。テストでスクリプトがこの定義と一致することを確かめます。

### ゲストとのやり取り

- `src/ssh.rs`：ホストからの SSH 接続を扱います。生成した `ssh_config` の `ProxyCommand` は `omvm __proxy` を呼びます。停止中の VM は `init.sh` なしで起動し、その後 `ssh.sock`（ゲストの vsock 22 番）に中継します。設定ディレクトリは `ProxyCommand` とワーカーの引数で渡すため、エディタなどに `OMVM_CONFIG_DIR` は不要です。
- `src/guest_script.rs`：ゲストスクリプト（SSH で渡すシェルスクリプト）を扱います。新しい VM で一度だけ設定ディレクトリの `init.sh` を実行します。`run` は `scripts/NAME.sh` を実行します。例は [recipes.md](recipes.md) にあります。選んだスクリプトだけを渡すため、更新は既存の VM にも反映されます。
- `src/action/`：ホストアクションです。ワーカーの中で `mod.rs` がゲストからの要求（vsock → `action.sock`）を受け、補助プロセスの `monitor.rs` を通して設定ディレクトリの `actions/NAME` を実行します。`path.rs` はスクリプトの `PATH` をホストユーザーのログインシェルから取得します。`control.rs` は CLI のために実行中のアクションの一覧表示とキャンセルを扱います。
- `crates/omvm-sansio-action/`：ゲストから受け取ったバイト列を解析し、アクションのトークン、キャンセル、終了ステータスを管理します。
- `src/sys.rs`：SSH プロキシ・アクションの補助プロセス・プライベートネットワークが使う poll(2)、ソケットのバッファサイズ、macOS で相手が閉じた後も失敗しない Unix ソケットの操作、特定の子プロセスだけへのディスクリプタの受け渡し、シェルと同じ形の終了ステータスです。
- `src/wait.rs`：期限までの条件のポーリングです。
- `src/parallel.rs`：複数の VM に同じ処理を数台ずつ並行して行います。

### ソースコードを読む場合の順番

1. `src/vmm/mod.rs` の `run`：libkrun に渡す構成の全体。
2. `crates/omvm-libkrun/src/lib.rs`：各設定に対応する libkrun の関数。
3. `guest/omvm-init`：ゲスト側の起動。
4. `src/lifecycle/mod.rs` の `start`：ワーカーの起動と SSH の待機。

ロック、イメージの保存（freeze）、ホストアクション、rescue は後回しで構いません。

## ホストアクションのライフサイクル

ワーカーは実行中のアクションを ID で管理します。ホストの CLI はゲスト用の `action.sock` とは別の、ホスト専用の Unix ソケット `actctl.sock` で、一覧表示とキャンセルを要求します。この経路は4つの実行枠を消費しません。

ワーカーはアクションごとに一時的な `omvm` ヘルパーを起動します。ヘルパーは継承した VM のファイルディスクリプタを閉じてから、スクリプトを個別のプロセスグループで実行するため、離脱したデーモンが VM のディスクやソケットを保持することはありません。ワーカーとの接続の EOF を監視し、ワーカーが `SIGKILL` で強制終了した場合もグループを後片付けします。

シグナル、終了ステータス、タイムアウトの設定は[ホストアクション](usage.md#ホストアクション)を参照してください。

## プライベートネットワークの実装

`network::change` は状態ディレクトリのロックの下で `networks.conf` を変更し、世代を1つ進めて保存します。`network create` と `network delete` はこれだけです。VM の所属を変える `create --network`、`update --network`/`--no-network`、`delete` は、VM のライフサイクルロックも取ってから `network::set` を呼びます。

```text
CLI                                   ワーカー                         ゲスト
network::change（networks.conf）
 └ Change::sync（ロックなし）
    └ 名前が変わる起動中の VM ─ SSH ──────────────────────────→ omvm-hosts
                                      lan::start
                                       ├ NIC ごとにソケットペアを libkrun に追加
                                       ├ net.sock で転送先に通知
                                       ├ omvm-lan スレッドを始める
                                       └ NIC・名前・世代を変数で渡す ───→ omvm-init
```

`Change` は変更前後の設定を持ちます。`sync` はロックを解放してから呼ぶので、起動途中の VM を待てます。

ワーカーは起動時の `networks.conf` から NIC を決めます。所属を変えられるのは停止中の VM だけなので、起動中に NIC は変わりません。

ゲストが持つ名前の世代は、起動後に `sync::record_boot`、反映後に `sync::update` が記録します。`network::set` が対象の稼働中ゲストの世代を集め、`Networks::set` がその情報から再利用できるアドレスを決めます。

フレームの転送、名前の書き込み、世代の扱いは [network.md](network.md#プライベートネットワーク) を参照してください。

## ロックと排他制御

VM の変更は、VM ごとのライフサイクルロックで直列化します。`init.sh` の実行前に VM ディレクトリをロックしてから、ライフサイクルロックを解放します。初期化がディレクトリロックを保持している間は、通常の `stop` と `image create` を拒否します。`stop -f` と `delete -f` は `init.sh` を中断できます。`update` は引数を読み込んでからロックを取り、VM の停止を確認して変更を適用します。ディスクは1つずつ作業コピー上で検査・変換し、成功後に元のイメージと差し替えます。複数ディスクの変更では、後続の処理が失敗しても先に完了した変更は保持されます。その他の設定、続いて所属ネットワークをディスク変更後に別途保存するため、後の処理が失敗しても先に完了した変更は戻りません。`update` は後続の処理に失敗した場合、適用済みのディスクリサイズを表示します。ディスクだけを変更する場合は設定を書き換えません。

VM の `lease` ロックを保持するのはワーカーだけです。起動側はワーカーの起動前に lease を空にし、ワーカーが自分の PID を書き込みます。lease は exec 時に閉じるので、補助プロセスには引き継がれません。強制停止では、その PID のハンドル（Linux では procfs のディレクトリ、macOS では PID とその世代）を取得し、lease がまだ保持されていることを確かめてから、ハンドル経由でシグナルを送ります。lease が保持されていれば、ハンドルの取得時点でワーカーは生きていたので、ハンドルはワーカーを指します。終了したプロセスのハンドルには、PID が再利用されていてもシグナルは届きません。Linux では `/proc` がワーカーとは別の PID 名前空間を参照している場合があるため、ハンドルのプロセスがワーカーであることも確かめ、そうでなければ失敗します。コマンドラインがどのリリースでも共通の `__worker VM_DIR LEASE_FD CONFIG_DIR` であり、その `LEASE_FD` が lease のファイルであることを条件とします。ワーカーはこの FD を終了まで開いたままにします。これは取り違えを防ぐためのもので、ワーカーを装う同じユーザーのプロセスは防ぎません。そのようなプロセスは、もともとワーカーにシグナルを送れます。

VM 間で共有する状態（ベースとイメージ）は、状態ディレクトリのロック1つで排他制御します。`create` のディスク準備、イメージの保存・削除がこれを取るので、コピー中のイメージは削除されません。

コマンドがライフサイクルロックや状態ディレクトリのロックを持って呼び出す関数は、そのガード（`lock::LifecycleGuard` または `lock::StateGuard`）を引数に取ります。ロックを取らずに呼び出すコードはコンパイルできません。
