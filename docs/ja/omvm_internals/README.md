# One More VM 内部構造と実装詳解

[English](../../omvm_internals/README.md) | 日本語

本書は、ローカル開発用の軽量な仮想マシンマネージャーである One More VM（`omvm`）の設計と実装を、ソースコードの抜粋とともに解説する技術書です。

`omvm` は Linux（KVM）と macOS（Apple シリコンの Hypervisor.framework）の両方で動作し、Ubuntu の仮想マシンを起動します。外部クレートへの依存はシステムコールを呼び出すための `libc` のみであり、常駐の管理デーモンや外部のネットワークプロキシに頼らず、単一の実行バイナリと数本のシェルスクリプトですべての機能を構成しています。

本書では、Rust のワークスペース（本体および `omvm-sansio-action`、`omvm-libkrun`、`omvm-sansio-model`、`omvm-nat`、`omvm-pin`、`omvm-sansio-netstack` クレート）とゲスト側のシェルスクリプトがどのように協調し、仮想化、ファイルシステム、ユーザー空間 TCP/IP NAT、プライベートネットワーク、プロセス管理、排他制御を実現しているのかを順を追って紐解きます。システムプログラミングに馴染みが薄い読者でも読み進められるよう、各章の冒頭や要所で OS や Linux カーネル、ネットワークプロトコルの基礎知識もあわせて解説します。

## 章構成

1. [第1章 全体像とアーキテクチャ — デーモンを持たない VM マネージャーの設計](01-architecture.md)
   - `omvm` の目的と設計方針
   - ワークスペース構成と仮想化の基礎知識（ハイパーバイザ、VMM、libkrun、virtio デバイス）
   - 単一バイナリによるマルチプロセス構成（8つの実行ロール）
   - 状態ディレクトリ（`$OMVM_HOME`）の構造とデータの寿命
2. [第2章 VMM ワーカーと動的ライブラリ呼び出し — `src/vmm/` と `crates/omvm-libkrun`](02-vmm-and-ffi.md)
   - 共有ライブラリの実行時動的ロード（`dlopen`、`dlsym`、`dladdr`）
   - `omvm-libkrun` クレートの C API ラッパーとコンテキスト構築
   - カーネルコマンドラインとゲスト初期化スクリプトへの変数注入
   - macOS の Hypervisor エンタイトルメントとリンカラッパー
3. [第3章 ゲストのブートストラップと階層化ファイルシステム — `guest/omvm-init`](03-guest-boot-and-filesystem.md)
   - OverlayFS、マウント名前空間（`unshare -m`）、`pivot_root` の仕組み
   - Alpine 起動用ルートと Ubuntu ルートの2段階構成
   - ディスクマウントとネットワーク設定の並列実行
   - `pivot_root` によるルート切り替えとサービスの起動・停止処理
4. [第4章 ベースシステム、スパースディスク、イメージ管理 — `src/base.rs`, `src/base_build.rs`, `src/disk.rs`, `src/image.rs`, `src/atomic_dir.rs`](04-base-disks-and-images.md)
   - スパースファイル、Copy-on-Write クローン（`clonefile` / `reflink`）、ハードリンク
   - ステージングとリネームによるアトミックなディレクトリ操作と自己修復
   - 使い捨て VM（`omvm __build`）による Ubuntu ベースイメージの構築
   - テンプレートによる高速なディスク作成と、`fsfreeze` を使った稼働中 VM のイメージ保存
5. [第5章 ロック設計とプロセスのライフサイクル管理 — `src/lock.rs`, `src/lifecycle/`, `crates/omvm-pin`](05-locks-and-lifecycle.md)
   - `flock(2)` によるファイルロックと FD 継承の制御
   - 型システムによるロック保持の保証（`StateGuard` と `LockedVm`）
   - 実行バイナリのピン留め（`.bin/`）とガベージコレクション
   - 1本の接続を維持する SSH 準備待機プローブと、PID 再利用を防ぐ強制停止（`omvm-pin` クレートの `pidfd` / `audit_token_t`）
6. [第6章 ネットワークの全体像とプライベートネットワーク — `src/vmm/nat.rs`, `src/vmm/lan.rs`, `src/network/`](06-networking.md)
   - ユーザーモード NAT、Unix データグラムソケットペア、ジャンボ MTU と TSO
   - `omvm __nat` 子プロセスの起動、準備完了パイプ、ライフタイム同期
   - プライベートネットワークのアドレス割り当てと世代管理（`networks.conf`）
   - ワーカー内蔵の L2 フレームスイッチ（`omvm-lan`）と `/etc/hosts` の動的同期
7. [第7章 組み込み IPv4 NAT スタックの実装 — `crates/omvm-nat`](07-builtin-nat.md)
   - ユーザー空間 TCP/IP スタックの基礎知識（チェックサム、フラグメント、TCP 状態遷移と輻輳制御）
   - `poll` イベントループとゲスト向けフレーム出力（遅延 ACK の統合とバックプレッシャー制御）
   - TCP コネクションの終端、NewReno 輻輳制御、アウトオブオーダー受信バッファ
   - UDP マッピング、非特権 ICMP Echo ソケット、Linux `IP_RECVERR` エラーキューによる ICMP エラー伝搬
   - ゲートウェイ DNS（`/etc/hosts` 参照、TTL キャッシュ、macOS `mDNSResponder` 連携）
8. [第8章 vsock 経由の SSH 接続とゲストスクリプト — `src/ssh.rs`, `src/guest_script.rs`](08-ssh-and-guest-scripts.md)
   - `AF_VSOCK`（Virtual Socket）と OpenSSH の `ProxyCommand`
   - 停止中 VM のオンデマンド自動起動
   - SSH 接続の中継（`relay_ready`）
   - SSH エージェントプロトコルの直接クエリと、ゲストスクリプトの直列化実行
9. [第9章 ホストアクションの仕組みとプロセス制御 — `src/action/`, `guest/omvm-action`](09-host-actions.md)
   - 最小権限の原則とホスト・ゲスト間 RPC
   - プロセスグループ、`waitid(WNOWAIT)`、`close_range(2)` の基礎知識
   - NUL 区切りプロトコル v4 と 用途ごとに分けた接続（実行・ステータス取得・キャンセル）
   - ゲストクライアントの実装と、独立した監視プロセス（`__action_monitor`）によるプロセスグループ管理
10. [第10章 CLI の構造、システムユーティリティ、パフォーマンス最適化 — `src/args.rs`, `src/commands.rs`, `src/completion.rs`, `src/sys.rs`, `src/parallel.rs`](10-cli-and-performance.md)
    - 外部クレートを使わないコマンドライン引数パーサと、`USAGE` を単一の情報源とするシェル補完
    - 複数 VM のデッドロックを防ぐロック取得と並列停止処理
    - Linux と macOS のシステムコール差分を吸収する `src/sys.rs`
    - ミリ秒単位の高速化を実現するパフォーマンス設計と、採用されなかった実験から学ぶトレードオフ

## ソースコードを読む順番

コードから読み始める場合は、次の順番がおすすめです。

1. `src/vmm/mod.rs` の `run`：libkrun に渡す構成の全体。
2. `crates/omvm-libkrun/src/lib.rs`：各設定に対応する libkrun の関数。
3. `guest/omvm-init`：ゲスト側の起動。
4. `src/lifecycle/mod.rs` の `start`：ワーカーの起動と SSH の待機。

## ソースコードとの対応表

| クレート・モジュール | 主な役割 | 解説する章 |
| --- | --- | --- |
| `src/main.rs` | エントリポイント、内部サブコマンドとユーザーコマンドの振り分け | 第1章、第10章 |
| `crates/omvm-libkrun/src/dl.rs` | `dlopen` / `dlsym` / `dladdr` のラッパー | 第2章 |
| `crates/omvm-libkrun/src/lib.rs` | `libkrun` C API の安全なラッパーとバージョン検証 | 第2章 |
| `src/vmm/mod.rs` | ワーカー（`__worker`）とビルダー（`__build`）の構成と起動 | 第2章 |
| `src/guest.rs` | ゲストスクリプトの埋め込み、変数注入、シェルエスケープ、定数定義 | 第2章、第3章 |
| `scripts/link-sign.sh` | macOS 向けのリンカラッパーと Hypervisor エンタイトルメント署名 | 第2章 |
| `guest/omvm-init` | ゲストの初期化、OverlayFS 構築、`pivot_root`、サービス・停止管理 | 第3章 |
| `src/atomic_dir.rs` | ステージング・退避・ゴミ箱を経由するアトミックなディレクトリ操作 | 第4章 |
| `src/file.rs` | アトミックなファイル書き換え（`replace` / `save`）、同一ファイル判定 | 第4章 |
| `src/base_build.rs`, `guest/omvm-build` | Ubuntu ベースイメージと Alpine 起動用ルートの構築 | 第4章 |
| `src/disk.rs` | ext4 スパースイメージの作成、テンプレート複製、クローン、リサイズ | 第4章 |
| `src/image.rs` | VM イメージの保存・一覧・削除 | 第4章 |
| `src/transfer.rs` | VM の tar.gz での書き出し（標準出力）と取り込み（標準入力） | – |
| `src/lock.rs` | `flock` による状態・ネットワーク・ライフサイクルのロックと解放待機 | 第5章 |
| `src/vm.rs`, `src/vm/create.rs`, `crates/omvm-sansio-model/src/config.rs`, `src/name.rs` | VM ディレクトリ管理、設定ファイルのパース、名前の検証 | 第1章、第4章、第5章 |
| `src/lifecycle/binary.rs` | 実行バイナリの `.bin/` へのハードリンクとピン留め | 第5章 |
| `src/lifecycle/mod.rs` | VM の起動・停止・凍結・プロビジョニングロックの引き継ぎ | 第5章 |
| `crates/omvm-pin/` | Linux（`pidfd`）と macOS（`audit_token_t`）のプロセス特定と強制終了 | 第5章 |
| `src/vmm/nat.rs` | `omvm __nat` 子プロセスの起動とライフタイム同期 | 第6章 |
| `crates/omvm-sansio-model/src/network.rs`, `src/network/`, `guest/omvm-hosts` | プライベートネットワークの構成管理と `/etc/hosts` の同期 | 第6章 |
| `src/vmm/lan.rs` | プライベートネットワークの L2 フレーム転送スレッド（`omvm-lan`） | 第6章 |
| `crates/omvm-nat/` | 組み込みユーザーモード IPv4 NAT（ARP、IPv4、TCP、UDP、ICMP、DNS） | 第7章 |
| `crates/omvm-sansio-netstack/` | I/O を行わないパケット処理、TCP 状態管理、DNS キャッシュ | 第7章 |
| `src/ssh.rs` | `ssh_config` 生成、プロキシ中継（`__proxy` / `__ssh_relay`）、エージェント確認 | 第8章 |
| `src/vmm/agent.rs` | ゲストからホストの SSH エージェントへの要求を絞る中継 | 第8章 |
| `src/guest_script.rs` | `init.sh` と `omvm run` の SSH 経由実行 | 第8章 |
| `crates/omvm-sansio-action/`, `src/action/`, `guest/omvm-action` | ホストアクションのサーバー、プロトコル、監視プロセス、ゲストクライアント | 第9章 |
| `src/args.rs`, `src/completion.rs` | CLI 引数パーサ、シェル補完生成 | 第10章 |
| `src/commands.rs` | 各サブコマンドのオーケストレーション | 第10章 |
| `src/sys.rs`, `src/wait.rs`, `src/parallel.rs` | システムコール補助、ポーリング待機、スレッドプール並列実行 | 第5章、第6章、第10章 |
