# パフォーマンス

[English](../performance.md) | 日本語

omvm の高速化について、採用した施策とそのトレードオフ、試して採用しなかったものを記録します。特に断りがなければ、数値は Apple M5・macOS での計測値です。libkrun は v0.6.0 までが 1.19.8、それより後が 2.0.0 です。

## 方針

- libkrun、libkrunfw、ホストの OpenSSH は標準のものをそのまま使います。libkrun やカーネルへのパッチが必要な変更は、効果が大きくても採用しません。
- VM ごとに変わらない処理は、ベースの作成時に一度だけ行います。
- 採用するのは、ばらつきの範囲を超えて一貫して速くなる変更だけです。負荷が高いときに動作が不安定になる変更は採用しません。
- ゲスト側の各段階は、`guest/omvm-init` に `echo M1 >/dev/kmsg` のような目印を入れ、SSH 経由の `sudo dmesg` で計ります。ホスト側は `console.log` に行が届いた時刻で計ります。
- 数値は[ベンチマーク](development.md#ベンチマーク)の手順で、1 vCPU・1 GiB の VM で計ります。前半の行は[使い方](usage.md)と同じ構成の Docker 入りの VM、後半の行は Docker のない最小構成の VM です。
- `main` は常に最新に保ちます。リリースするときは `main` をそのリリース名に置き換え、その上に新しい `main` を追加します。リリースの節はその後は更新しません。

## main

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 49 | 33 | 77 |
| 停止中の VM への `omvm ssh`（自動で起動） | 116 | 109 | 123 |
| `omvm run` | 43 | 33 | 66 |
| `omvm exec NAME -- omvm-action id`（最初のホストアクション） | 140 | 122 | 432 |
| `omvm exec NAME -- omvm-action id`（2回目のホストアクション） | 44 | 39 | 74 |
| `omvm cp` 256 MiB（ホストから VM） | 606 | 589 | 647 |
| `omvm cp` 256 MiB（VM からホスト） | 409 | 398 | 469 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop`（使用後） | 81 | 78 | 141 |
| `omvm stop`（`omvm start` の 1 秒後） | 61 | 56 | 66 |
| `omvm start` | 58 | 57 | 59 |
| `omvm create --image` | 80 | 78 | 117 |
| `omvm delete -f` | 20 | 19 | 21 |
| `omvm image create` | 25 | 22 | 29 |
| `omvm create --no-image` | 63 | 61 | 66 |
| `omvm stop`（最小構成） | 14 | 14 | 15 |
| `omvm start`（最小構成） | 51 | 48 | 57 |
| `omvm delete -f`（最小構成） | 7 | 6 | 7 |
| `omvm image delete` | 14 | 14 | 33 |

## v0.8.0

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 49 | 33 | 77 |
| 停止中の VM への `omvm ssh`（自動で起動） | 116 | 109 | 123 |
| `omvm run` | 43 | 33 | 66 |
| `omvm exec NAME -- omvm-action id`（最初のホストアクション） | 140 | 122 | 432 |
| `omvm exec NAME -- omvm-action id`（2回目のホストアクション） | 44 | 39 | 74 |
| `omvm cp` 256 MiB（ホストから VM） | 606 | 589 | 647 |
| `omvm cp` 256 MiB（VM からホスト） | 409 | 398 | 469 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop`（使用後） | 81 | 78 | 141 |
| `omvm stop`（`omvm start` の 1 秒後） | 61 | 56 | 66 |
| `omvm start` | 58 | 57 | 59 |
| `omvm create --image` | 80 | 78 | 117 |
| `omvm delete -f` | 20 | 19 | 21 |
| `omvm image create` | 25 | 22 | 29 |
| `omvm create --no-image` | 63 | 61 | 66 |
| `omvm stop`（最小構成） | 14 | 14 | 15 |
| `omvm start`（最小構成） | 51 | 48 | 57 |
| `omvm delete -f`（最小構成） | 7 | 6 | 7 |
| `omvm image delete` | 14 | 14 | 33 |

### 施策

| 分類 | 施策 | 効果 | トレードオフ |
| --- | --- | --- | --- |
| SSH | SSH プロキシ専用のプロセスグループと、メモリへの溜め込みをやめる。libkrun 2.0 は、ホスト側のソケットが1つ満杯になっても VM の他の vsock 接続を止めない | `cp` は誤差の範囲で変わらない | 停止した `ssh`（Ctrl-Z）が止めるのは自分の接続だけになる |
| プライベートネットワーク | 全 VM の `/etc/hosts` を生成して比較せず、ネットワークごとにメンバーと IP を比較する。空き IP の検索には使用中と再割り当て待ちのアドレスの集合を使う。複数ネットワークでの短い名前の判定は相手ごとに出現回数を先に数える | 下表 | 比較と割り当てに一時的な集合を使う |
| プライベートネットワーク | `networks.conf` の更新をディスク操作と別のロックで直列化 | Linux で 16 MiB の乱数データを含む VM の `import` 中に `network create` が 86.94 → 1.86 ms、単独では 2.28 → 2.23 ms（各30回の中央値） | ロックファイルが1つ増える |
| DNS | ホストの `/etc/hosts` は変更時にだけ解析し、名前で引く | Apple M2 で 1,024 行にない名前の検索が 48.26 → 0.07 µs（ファイルの変更確認と DNS 通信を除く、2,048 回ずつ9組の中央値） | 名前とアドレスの索引を保持する |
| NAT | UDP 転送の相手を待受ソケットと送信元で引く。UDP と ping の期限を毎回走査せず、最初の期限に達したら再計算する | Apple M2 で UDP 送信元 1,024 個を順に使い、ループバックから NAT を経てゲスト側ソケットに届くまでが 24.36 → 19.32 µs（4,096 回ずつ9組の中央値）。送信元1個では 15.45 → 15.17 µs | 逆引き用の表が増える。期限を延長すると、元の期限にも一度起きることがある |

### プライベートネットワークへの参加

Apple M2 で、停止中の VM を模した設定を用意し、`omvm update target --network lan` で1台追加しました。変更前後の実行順を交互に入れ替えた各10回の中央値です。起動中のゲストへの SSH による反映は含みません。

| 参加後の台数 | 変更前 | 変更後 |
| ---: | ---: | ---: |
| 4 | 3.59 ms | 3.56 ms |
| 32 | 4.42 ms | 3.67 ms |
| 128 | 22.71 ms | 4.84 ms |
| 250 | 104.60 ms | 6.17 ms |
| 500 | 677.53 ms | 9.05 ms |

## v0.7.0

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 49 | 34 | 80 |
| 停止中の VM への `omvm ssh`（自動で起動） | 113 | 108 | 118 |
| `omvm run` | 42 | 32 | 64 |
| `omvm exec NAME -- omvm-action id`（最初のホストアクション） | 138 | 126 | 351 |
| `omvm exec NAME -- omvm-action id`（2回目のホストアクション） | 46 | 39 | 64 |
| `omvm cp` 256 MiB（ホストから VM） | 608 | 587 | 619 |
| `omvm cp` 256 MiB（VM からホスト） | 407 | 385 | 414 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop`（使用後） | 84 | 81 | 89 |
| `omvm stop`（`omvm start` の 1 秒後） | 53 | 49 | 56 |
| `omvm start` | 58 | 56 | 63 |
| `omvm create --image` | 79 | 76 | 121 |
| `omvm delete -f` | 19 | 19 | 21 |
| `omvm image create` | 25 | 18 | 29 |
| `omvm create --no-image` | 63 | 58 | 72 |
| `omvm stop`（最小構成） | 15 | 12 | 28 |
| `omvm start`（最小構成） | 50 | 49 | 56 |
| `omvm delete -f`（最小構成） | 7 | 6 | 7 |
| `omvm image delete` | 14 | 13 | 34 |

### 施策

効果は、libkrun 2.0.0 で各施策の前後を10回か15回ずつ計った中央値の比較です。

| 分類 | 施策 | 効果 | トレードオフ |
| --- | --- | --- | --- |
| 起動 | 起動用ルートを読み取り専用にし、libkrun 2.0 のキャッシュ方針 `Always` で共有して、ゲストがファイルを開き直してもデータのキャッシュを使い続けるようにする | `start` が 76 ms → 59 ms、`start`（最小構成）が 65 ms → 50 ms。入れ子の KVM 上の Linux で `start`（最小構成）が 3,203 ms → 2,161 ms | なし。VM の動作中に起動用ルートを変更するものはない |
| 起動 | Linux で、カーネルが対応していれば libkrun 2.0 にゲストメモリの透過的ヒュージページを使わせる | 入れ子の KVM 上の x86_64 で `start`（最小構成）が 1,334 ms → 1,224 ms | 起動後のワーカーの常駐メモリが約 10 MiB 増える |
| 停止 | Docker の開始フックで dockerd を `flock` 経由で起動し、停止フックでは dockerd の終了を 50 ms 間隔で確認する代わりにロックの解放を待つ | `start` の1秒後の `stop` が 111 ms → 53 ms、使用後の `stop` が 139 ms → 84 ms（30回） | dockerd の動作中、待機するプロセスが1つ増える |

## v0.6.0

### 数値

v0.5.0 までの `omvm delete -f` の行は、Docker 入りの VM と最小構成の VM を合わせた値です。

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 41 | 35 | 48 |
| 停止中の VM への `omvm ssh`（自動で起動） | 169 | 162 | 175 |
| `omvm run` | 39 | 34 | 45 |
| `omvm exec NAME -- omvm-action id`（最初のホストアクション） | 134 | 128 | 351 |
| `omvm exec NAME -- omvm-action id`（2回目のホストアクション） | 48 | 38 | 57 |
| `omvm cp` 256 MiB（ホストから VM） | 610 | 554 | 661 |
| `omvm cp` 256 MiB（VM からホスト） | 373 | 362 | 380 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop`（使用後） | 130 | 74 | 139 |
| `omvm stop`（`omvm start` の 1 秒後） | 59 | 51 | 129 |
| `omvm start` | 119 | 117 | 123 |
| `omvm create --image` | 148 | 142 | 189 |
| `omvm delete -f` | 20 | 19 | 32 |
| `omvm image create` | 97 | 71 | 116 |
| `omvm create --no-image` | 124 | 120 | 158 |
| `omvm stop`（最小構成） | 14 | 10 | 15 |
| `omvm start`（最小構成） | 111 | 110 | 112 |
| `omvm delete -f`（最小構成） | 6 | 6 | 7 |
| `omvm image delete` | 14 | 13 | 16 |

## v0.5.0

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `omvm ssh` | 42 | 36 | 49 |
| 停止中の VM への `omvm ssh`（自動で起動） | 176 | 168 | 182 |
| `omvm run` | 41 | 35 | 46 |
| `omvm exec NAME -- omvm-action id`（最初のホストアクション） | 136 | 132 | 181 |
| `omvm exec NAME -- omvm-action id`（2回目のホストアクション） | 49 | 42 | 58 |
| `omvm cp` 256 MiB（ホストから VM） | 588 | 546 | 684 |
| `omvm cp` 256 MiB（VM からホスト） | 374 | 368 | 380 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop`（使用後） | 124 | 67 | 135 |
| `omvm stop`（`omvm start` の 1 秒後） | 56 | 49 | 122 |
| `omvm start` | 121 | 117 | 126 |
| `omvm create --image` | 142 | 140 | 182 |
| `omvm delete -f` | 13 | 6 | 22 |
| `omvm image create` | 83 | 59 | 112 |
| `omvm create --no-image` | 124 | 120 | 137 |
| `omvm stop`（最小構成） | 11 | 10 | 15 |
| `omvm start`（最小構成） | 109 | 108 | 111 |
| `omvm image delete` | 14 | 14 | 31 |

### 施策

効果は、同じ手順で計った v0.4.1 の中央値との比較です。

| 分類 | 施策 | 効果 | トレードオフ |
| --- | --- | --- | --- |
| 作成 | ワーカーが実行する `omvm` を VM ディレクトリごとではなく、バイナリごとに1回 `$OMVM_HOME/.bin/` にリンクする | 新しい VM で、macOS が新しいリンクを初めて exec するときのコスト（約20 ms）がなくなった | 古いビルドのバイナリは、`start` か `delete` がそれを実行するワーカーがないと確かめるまで残る |
| 作成 | 既定サイズの空の `overlay.img` と `storage.img` を、フォーマットせずに `$OMVM_HOME/.templates/` から複製する | ディスクごとの `mke2fs` がなくなった。上の施策と合わせて `create --no-image` が 165 ms → 126 ms | 既定以外のサイズは従来どおりフォーマットする |
| 作成 | `create --image` で、ベースと overlay のコピーを並列にする | 上の施策と合わせて `create --image` が 171 ms → 143 ms | なし |
| 作成 | 起動用ルートを BusyBox、musl、`omvm-init` が使うアプレットだけにする | `delete -f` が 38 ms → 14 ms、`image delete` が 28 ms → 14 ms | `pivot_root` の前の `omvm-init` は、それらのアプレットしか使えない。このリリースで作ったベースに適用される |
| 起動 | libkrun を読み込む前に NAT の子プロセスを起動し、ポートの確保が終わるのをパイプで待つ | libkrun の設定中に NAT がポートを確保する | なし |
| 起動 | `ssh-add -L` を実行せず、`SSH_AUTH_SOCK` 経由で SSH エージェントに鍵を問い合わせる | `--ssh-agent` の VM の起動で exec が1回減った | なし |
| 起動 | 3つのディスクをネットワークの設定中にマウントし、ゲストの `/run`、`/tmp`、鍵、ホストアクション、`sshd_config` を `pivot_root` の前に BusyBox で準備する | Ubuntu の 10 MB の uutils coreutils を初めて exec するコスト（約3 ms）がなくなった | なし |
| 起動 | `/omvm-init services` は SSH エージェント、プライベートネットワーク、`/etc/hosts` から消す名前、`start.d` のフックのいずれかがあるときだけ動かし、それ以外は `sshd` を直接起動する | 上の施策と合わせて `start` が 135 ms → 120 ms、`start`（最小構成）が 126 ms → 111 ms、停止中の VM への `ssh NAME.omvm` が 193 ms → 169 ms | なし |
| 起動 | 停止要求と凍結の中継を `sshd` の後に起動し、内容が同じ `/etc/resolv.conf` は書き直さない | 中継が `sshd` と vCPU を取り合わない。`/etc/resolv.conf` が overlay にコピーアップされない | 中継が始まるまで停止要求は拒否される。ホストは再試行する |
| 起動 | ホストは SSH の準備完了を、200 ms ごとに接続し直さず1本の接続で待つ。ゲストの SSH 中継は、`sshd` が待ち受けるまで 1 ms 間隔で再試行し続ける | 接続ごとに1秒再試行する中継が溜まらず、1 vCPU のゲストで起動と CPU を取り合わない。入れ子の KVM 上の Linux で、`start` の同時実行が3台で 25秒 → 9秒、4台で30秒のタイムアウト → 13秒 | なし |
| 停止 | ワーカーと NAT がロックを手放すのを、10 ms 間隔のポーリングではなくスレッドでのブロッキング `flock` で待つ | 下の施策と合わせて `stop`（使用後）が 151 ms → 100 ms、`stop`（最小構成）が 29 ms → 13 ms | 待つたびにスレッドを1つ使う |
| 停止 | フックがなければ `stop.d` を飛ばし、`sync` はアンマウントに失敗したときだけ行う | `nsenter` が1回、`sync` が2回減った | なし |
| 停止 | `stop --all` と `delete --all` で、ホストの CPU 数の半分の台数ずつ並行して VM を停止する | 1台ずつ止める場合と比べて、Docker のある VM 4台で `stop --all` が 175 ms → 61 ms、8台で 329 ms → 149 ms。8台の `delete --all -f` が 297 ms → 276 ms。4 CPU の入れ子の KVM 上の Linux で、最小構成の VM 4台の `stop --all` が 1,074 ms → 896 ms | なし |
| ホストアクション | ゲストのクライアントで、UUID、UID、GID を `cat`、`mktemp`、`id` ではなくシェルの組み込みコマンドで読み、stdin が空なら入力を送らず、終了ステータスは1行だけ読む。ホストでは、アクションに書き込みスレッドなしの空の stdin を渡し、Linux では継承した記述子を `close_range` で閉じる | `ssh NAME.omvm omvm-action id` が 57 ms → 49 ms | なし |
| ホストアクション | アクションの `PATH` を、VM 起動後の最初のアクションでホストユーザーのログインシェルから取得し、VM が停止するまで使い回す | Zed などの SSH クライアントがシェルの起動ファイルを読まずに VM を起動しても、アクションは起動ファイルで設定した `PATH` で動く | VM の最初のアクションが約90 ms 遅くなる。最初が 136 ms、2回目が 49 ms |
| データ転送 | `ssh.sock` のソケットバッファを 1 MiB にし、256 KiB 単位で中継し、`scp` に `-X buffer=261120 -X nrequests=128` を渡す | `omvm cp` 256 MiB（ホストから VM）が 678 ms → 602 ms | なし |
| ネットワーク | gvproxy を、VM ごとに `omvm __nat` の子プロセスとして動く組み込みの IPv4 NAT に置き換える | 同じ時間帯に計った gvproxy との比較で、TCP（1ストリーム）がゲストからホストへ 25.4 → 35.7 Gbit/s、ホストからゲストへ 12.0 → 38.3 Gbit/s、`-p` 経由のホストからゲストへ 12.0 → 37.6 Gbit/s、`-p` 経由のゲストからホストへ 24.1 → 33.1 Gbit/s。TCP の往復時間の中央値が 69 µs → 49 µs、キャッシュされた DNS の応答が 280 µs → 33 µs。NAT の常駐メモリが転送前 24 MiB → 2.1 MiB、転送後 157 MiB → 6.8 MiB。コマンドの所要時間は変わらない | NAT 制御 API はない |
| SSH | `omvm ssh`、`run`、`cp` から `ssh` と `scp` を exec し、`ProxyCommand` をユーザーのシェルではなく `/bin/sh` で動かす | `omvm ssh` が 47 ms → 39 ms、`omvm run` が 43 ms → 38 ms | なし |
| SSH | ゲストの SSH 中継の backlog を5から128にし、`sshd` の `MaxStartups` を既定の 10:30:100 から 1024:30:1024 にする | 認証前の接続が10本を超えても、同時接続がリセットも切断もされない。入れ子の KVM 上の Linux で、1台への SSH 320本を64本ずつ同時に接続したときの成功が 27本 → 320本 | なし |

## v0.4.1

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 39 | 33 | 58 |
| `omvm ssh` | 43 | 37 | 78 |
| 停止中の VM への `ssh NAME.omvm`（自動で起動） | 190 | 179 | 208 |
| `omvm run` | 42 | 35 | 83 |
| `ssh NAME.omvm omvm-action id`（ホストアクション） | 55 | 51 | 268 |
| `omvm cp` 256 MiB（ホストから VM） | 692 | 624 | 833 |
| `omvm cp` 256 MiB（VM からホスト） | 376 | 366 | 398 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop`（使用後） | 140 | 78 | 148 |
| `omvm stop`（`omvm start` の 1 秒後） | 74 | 52 | 140 |
| `omvm start` | 136 | 132 | 184 |
| `omvm create --image` | 167 | 161 | 257 |
| `omvm delete -f` | 43 | 30 | 47 |
| `omvm image create` | 84 | 56 | 107 |
| `omvm create --no-image` | 165 | 156 | 189 |
| `omvm stop`（最小構成） | 29 | 26 | 29 |
| `omvm start`（最小構成） | 127 | 123 | 142 |
| `omvm image delete` | 27 | 26 | 51 |

### 施策

| 分類 | 施策 | 効果 | トレードオフ |
| --- | --- | --- | --- |
| 起動 | VM ディレクトリの `omvm` が同じファイルへのリンクなら作り直さない。macOS は新しいリンクを初めて exec するときに約20 ms かかることがある | `start` が 139 ms → 124 ms、停止中の VM への `ssh NAME.omvm` が 200 ms → 177 ms | なし |
| プライベートネットワーク | NIC に TSO 用の受信バッファを使い、MTU を 1500 ではなく `eth0` と同じ 65520 にする | 2 vCPU の VM 2台の間の TCP が約 4.2 Gbit/s → 37 Gbit/s（iperf3）。遅延と小さいパケットは変わらない | なし |
| データ転送 | macOS の libslirp と Linux の passt を、vfkit モードの gvproxy に置き換える。vfkit モードではフレームを Unix データグラムとして libkrun とやりとりする。gvproxy の QEMU モード（Unix ストリーム）はゲストへの方向が遅かった（macOS で約 650〜720 MB/s） | 2 vCPU の VM と TCP で 2 GiB をやりとりしたとき、macOS では、ゲストからホストへが 1,134 → 2,204 MB/s、ホストからゲストへが 1,139 → 1,816 MB/s、`-p` 経由のホストからゲストへが 1,128 → 1,865 MB/s、`-p` 経由のゲストからホストへが 1,382 → 3,718 MB/s。入れ子の KVM 上の Linux では、それぞれ 717 → 1,112、276 → 753、291 → 787、619 → 1,056 MB/s | VM ごとに gvproxy のプロセスが動き、常駐メモリが約 25〜47 MB。macOS では `start` が約 15 ms 遅くなる |
| SSH | VM ディレクトリの `omvm-ssh-proxy` を exec せず、`omvm __proxy` がそのまま中継する | 接続ごとに exec が1回減った。`ssh NAME.omvm` が 40 ms → 38 ms、`omvm ssh` が 46 ms → 42 ms、`omvm run` が 43 ms → 40 ms | macOS のアクティビティモニタで、実行ファイル名から SSH プロキシと VM 本体を区別できない |

## v0.3.0

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 39 | 34 | 46 |
| `omvm ssh` | 45 | 40 | 49 |
| 停止中の VM への `ssh NAME.omvm`（自動で起動） | 174 | 170 | 180 |
| `omvm run` | 41 | 36 | 45 |
| `ssh NAME.omvm omvm-action id`（ホストアクション） | 53 | 52 | 259 |
| `omvm cp` 256 MiB（ホストから VM） | 696 | 626 | 740 |
| `omvm cp` 256 MiB（VM からホスト） | 369 | 363 | 446 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` | 89 | 59 | 147 |
| `omvm start` | 123 | 122 | 124 |
| `omvm create --image` | 152 | 150 | 177 |
| `omvm delete -f` | 38 | 32 | 63 |
| `omvm image create` | 86 | 63 | 109 |
| `omvm create --no-image` | 135 | 131 | 154 |
| `omvm stop`（最小構成） | 27 | 16 | 29 |
| `omvm start`（最小構成） | 114 | 113 | 116 |
| `omvm image delete` | 27 | 27 | 47 |

### 施策

| 分類 | 施策 | 効果 | トレードオフ |
| --- | --- | --- | --- |
| 作成 | 起動用ルートのディレクトリを、ファイルごとの `cp -c` ではなく1回の `clonefile(2)` で複製する | 60 ms → 4 ms | APFS 以外では `cp` にフォールバック。reflink のない Linux では VM ごとに約220 MiB を実コピー |
| 作成 | `omvm create --image --overlay` では、複製した overlay を VM の公開前にリサイズし、再度の複製をしない | 複製が1回減る | なし |
| 起動 | Kata Containers と同じく、カーネルに `cryptomgr.notests=1` を渡す | 約40 ms | 暗号実装の不具合を起動時に検出しない |
| 起動 | `/omvm-init` をメモリから提供し（`krun_fs_add_overlay_file`）、SSH の鍵をスクリプトの変数で渡す | virtio-fs デバイスとそのマウントが1つ減る | スクリプトにホスト鍵が入る。読めるのは起動時の名前空間の root だけ |
| 起動 | ホストアクションのクライアント、名前、使い方も同じ変数で渡し、マウント、`install`、名前ごとの `ln` ではなくシェルの組み込みコマンドで書き込む | `--actions` の準備が 5.2 ms → 1.3 ms | ホストアクションごとにリンクではなく 3 KiB のクライアントのコピーを置く |
| 起動 | `start.d` のフックを `sshd` が PID ファイルを書いてから実行する | Docker のある VM の `start` が 124 ms → 115 ms。フックが `sshd` と CPU を奪い合わなくなった | Docker の起動が数 ms 遅れる。起動直後の停止はフックを待つため（最大1秒）、30〜90 ms かかる |
| 起動 | base と overlay のディスクを同時にマウントし、storage はネットワーク設定と並行してマウントする | それぞれ数 ms | なし |
| 起動 | ネットワークを1回の `ip -batch` で設定する | 数 ms | なし |
| 停止 | 起動処理のマウントを、マウントごとではなく1回の `umount` で外す | 約8 ms。Docker のある VM の `stop` が 39 ms → 29 ms | なし |
| ホストアクション | 終了状態を2つ目の接続で返し、ゲストのクライアントは socat と perl の中継ではなく、ブロッキングの読み書き（socat の `nofork`）で通信する | ゲストが出力を読む前にホストが閉じても止まらなくなった。libkrun はクレジット0で接続をリセットし、Linux はその後ソケットを書き込み可能と報告しない | 呼び出しごとに約2 ms 遅くなる。`ssh NAME.omvm omvm-action id` が 51 ms → 53 ms |
| SSH | SSH のプロキシを独自のプロセスグループで動かし、SSH が読まない間はゲストの出力をメモリに保持する | 停止した `ssh`（Ctrl-Z）が、VM のほかの SSH 接続と停止要求を止めなくなった。libkrun はホスト側のソケットが1つ満杯になると vsock 接続をすべて止める | 停止した接続ごとに SSH のチャネルウィンドウ（約2 MiB）までメモリを使う。`cp` と `ssh` はばらつきの範囲で変わらない |
| ホストのコマンド | `omvm list` で、ディスクごとのメタデータを1回だけ読み、出力をバッファする | システムコールと書き込みが減った | なし |
| ホストのコマンド | ホストアクションのリクエストのヘッダーを、1バイトずつではなくバッファ経由で読む | システムコールが減った | なし |
| ホストのコマンド | コンソールログの行を、行ごとにバッファをずらさずにまとめて処理する | 行ごとのコピーがなくなった | なし |

## v0.2.0

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 38 | 34 | 45 |
| `omvm ssh` | 41 | 38 | 46 |
| 停止中の VM への `ssh NAME.omvm`（自動で起動） | 234 | 227 | 241 |
| `omvm run` | 39 | 36 | 46 |
| `omvm cp` 256 MiB（ホストから VM） | 677 | 656 | 706 |
| `omvm cp` 256 MiB（VM からホスト） | 369 | 365 | 378 |
| `omvm list` | 3 | 3 | 3 |
| `omvm stop` | 91 | 60 | 150 |
| `omvm start` | 186 | 181 | 189 |
| `omvm create --image` | 265 | 257 | 294 |
| `omvm delete -f` | 41 | 32 | 47 |
| `omvm image create` | 170 | 162 | 181 |
| `omvm create --no-image` | 233 | 224 | 260 |
| `omvm stop`（最小構成） | 27 | 25 | 36 |
| `omvm start`（最小構成） | 165 | 159 | 168 |
| `omvm image delete` | 28 | 26 | 49 |

### 施策

| 分類 | 施策 | 効果 | トレードオフ |
| --- | --- | --- | --- |
| 作成 | 書き込まれない `base.img` を VM とイメージにハードリンクする | VM どうしでブロックとホストのページキャッシュを共有する | なし |
| データ転送 | ゲストの MTU を 65520 にし、TSO 用の受信バッファを使う。passt にも渡す | ゲストからホストへの TCP が約370 MB/s → 1 GB/s、ホストからゲストへのポート転送が約730 MB/s → 1.17 GB/s | なし |
| データ転送 | SSH を中継する socat のバッファを 8 KiB から 256 KiB にする | ゲストからホストへの SSH が約3倍速くなった | なし |
| データ転送 | ゲストへの SSH で AES-GCM を優先する | AES 命令があれば ChaCha20 より速い | なし |
| パッケージ | dpkg の `force-unsafe-io` を設定し、dpkg の実行ごとに1回だけ `sync` する | 展開したファイルごとの同期がなくなった | インストール中のクラッシュでパッケージが壊れることがある（[ファイルシステム](filesystem.md)を参照） |

## v0.1.0

### 数値

| コマンド | 中央値（ms） | 最小（ms） | 最大（ms） |
| --- | ---: | ---: | ---: |
| `ssh NAME.omvm` | 39 | 34 | 46 |
| `omvm ssh` | 43 | 38 | 45 |
| 停止中の VM への `ssh NAME.omvm`（自動で起動） | 227 | 220 | 238 |
| `omvm run` | 41 | 36 | 47 |
| `omvm cp` 256 MiB（ホストから VM） | 994 | 967 | 1030 |
| `omvm cp` 256 MiB（VM からホスト） | 744 | 735 | 757 |
| `omvm list` | 3 | 3 | 4 |
| `omvm stop` | 91 | 62 | 134 |
| `omvm start` | 178 | 177 | 184 |
| `omvm create --image` | 286 | 271 | 288 |
| `omvm delete -f` | 42 | 31 | 52 |
| `omvm image create` | 180 | 167 | 186 |
| `omvm create --no-image` | 251 | 245 | 258 |
| `omvm stop`（最小構成） | 28 | 25 | 28 |
| `omvm start`（最小構成） | 164 | 158 | 167 |
| `omvm image delete` | 33 | 32 | 58 |

### 施策

| 分類 | 施策 | 効果 | トレードオフ |
| --- | --- | --- | --- |
| 作成 | ベースを事前に作成する。以前は VM ごとに初回起動時に OpenSSH と socat のインストール、所有者の修正、セットアップ用のログインを行っていた | `create` から `ssh` まで 1,234 ms → 255 ms（当時の Alpine ベース） | Ubuntu ベースの `omvm init` に約25秒 |
| 作成 | `init.sh` が空ならセットアップ用の SSH 接続を省略する | 上記に含む | なし |
| 作成 | 鍵とディスクを並行して準備する | ディスクの準備が約130 ms → 45 ms | なし |
| 起動 | ゲストの確認を 10 ms 間隔にし、準備完了は SSH のバナーだけで判定する | 他の変更と合わせて `start` が約230 ms → 165 ms | なし |
| 停止 | 固定の待ち時間をやめて 50 ms 間隔で終了を確認し、プロセスの走査をプロセスごとの fork ではなくシェルのテストで行う | 他の変更と合わせて `stop` が約215 ms → 100 ms | なし |
| 停止 | containerd を dockerd とは別に起動する。dockerd は自分で起動した containerd の終了を1秒に1回しか確認しない | Docker のある VM の `stop` が1秒を超えなくなった | なし |
| 停止 | 起動中の VM の `omvm image create` で、ベースをフリーズの外で複製する。ライフサイクルのロックでベースは変わらない | フリーズが 75 ms → 3 ms | なし |
| データ転送 | macOS で libslirp のソケットバッファを広げる。Unix データグラムソケットは既定で 4 KiB しかなく、バースト時にフレームが落ちていた | フレーム落ちとプロビジョニングのタイムアウトがなくなった | なし |
| データ転送 | slirp の中継で、1回のポーリングにつきゲストのフレームを最大64個読む | ゲストからホストへの転送が約3分の1速くなり、CPU 時間が約4分の1減った | なし |
| データ転送 | SSH の中継に `nodelay` を付ける | SSH のハンドシェイクの往復ごとの Nagle の遅延がなくなった | なし |
| パッケージ | apt のパッケージキャッシュをメモリ上に作る | overlay ごとに約100 MB 減った | `apt` の実行ごとにキャッシュを作り直す |

## 残りのコスト

起動時間のうち、次の部分は omvm からは制御できません。printk の時刻0より前のカーネル初期化に約35 ms（libkrun と libkrunfw）、ゲストメモリ 1 GiB あたり約4 ms かかります。Ubuntu 26.04 の coreutils は 10 MB の uutils マルチコールバイナリで、最初の `mkdir` や `install` に約3 ms かかります。

Ubuntu ベースは、以前の Alpine ベースより少し遅くなります（`create` +30 ms、`start` +15 ms、`ssh` +3〜8 ms）。差が大きいのはパッケージのインストールです（`apt-get update` は初回に約6秒）。

プライベートネットワークは、2 vCPU の VM 2台の間で小さいフレームを毎秒約40万個通します。送信側ゲストの vCPU と libkrun の virtio-net ワーカーが埋まっています。`omvm-lan` スレッドの時間の大半は1フレームずつの `recvfrom` と `write` で、macOS には `recvmmsg` がありません。

## 採用しなかった実験

| 実験 | 結果 |
| --- | --- |
| KVM のメモリマッピングの先行作成 | 入れ子の KVM 上の Linux で起動が 1,840 ms → 950 ms。専用の libkrun が必要で、常駐メモリも増える |
| SSH バナーの待ち時間を 25 ms に短縮 | 950 ms → 810 ms。負荷が高いと接続を閉じ続けるおそれがある |
| バナー確認のソケットを OpenSSH に引き渡す | 遅くなった |
| ホストの確認を 10 ms より短い間隔にする、中継を nice で動かす | 短縮なし |
| 停止時のプロセスの終了確認を 50 ms から 10 ms 間隔にする | 短縮なし |
| `rcu_expedited`、`pci=off`、`acpi=off`、`ia32_emulation=0` などのカーネルパラメータ | 短縮なし、またはばらつきの範囲内 |
| `CONFIG_DEFERRED_STRUCT_PAGE_INIT` | 短縮なし。処理が後に移るだけ |
| virtio-fs の DAX、free page reporting の無効化 | 短縮なし |
| ゲストのバイナリの先読み | 約1 ms |
| SSH のプロキシで、SSH が読まない間だけの `poll` ではなく読み取りスレッドを使う | `omvm cp` 256 MiB の VM からホストへのコピーが 373 ms → 405 ms |
| ゲストのディスクの `read_ahead_kb` を下げる | 約78 ms 遅くなった。書き込み自体が遅い |
| メモリを 128〜512 MiB にする、vCPU を2にする | 一貫した短縮なし。2 vCPU は遅くなった |
| `MADV_POPULATE_WRITE` の2スレッド化、`TCP_QUICKACK` | 短縮なし |
| Linux で passt の代わりに libslirp を使う | 入れ子の KVM 上で TCP で 2 GiB を送ると、ゲストからホストへが 717 → 189 MB/s、`-p` 経由のホストからゲストへが 285 → 195 MB/s、`-p` 経由のゲストからホストへが 728 → 236 MB/s。ソケットバッファを大きくしても変わらなかった |
| OpenSSH の `ControlMaster` と `ControlPersist` | 2回目以降の `ssh`、`omvm ssh`、`omvm run`、ホストアクションが 7〜16 ms。VM ごとに `ssh` と `omvm __proxy` のプロセス、制御ソケットが残る |
| フレームごとのアドレス解決を省くため、`omvm-lan` のソケットを唯一の相手に接続する | Linux では接続済みの Unix データグラムソケットが他のソケットからのデータグラムを拒否するため、後から起動した VM が届かない |
| libkrun を `RTLD_LAZY` で読み込む | libkrun の依存ライブラリにないシンボルが、読み込み時ではなく呼び出し時に失敗する |
| ホストアクションのクライアントで、`git` を実行する前にシェルのテストで Git リポジトリを判定する | リポジトリの外で `git` の exec が1回減る。Git のリポジトリ探索の一部を作り直すことになる |
| SSH 中継の再試行を 10 ms 間隔にする | 入れ子の KVM 上では `start` の同時実行が速くなった。macOS では `sshd` が待ち受けてから中継が接続するまで最大 10 ms 遅れ、停止中の VM への `ssh NAME.omvm` が 169 ms → 183 ms |
| `stop --all` で、ホストの CPU 数以上の台数を並行して停止する | 4 CPU の入れ子の KVM 上の Linux で、最小構成の VM を全台同時に止めると、4台の `stop --all` が 1,074 ms → 1,299 ms、8台が 2,062 ms → 5,375 ms |
| x86_64 の Linux で、virtio-MMIO の代わりに libkrun 2.0 の virtio-PCI を使う | 入れ子の KVM 上で、ゲスト内の 4 KiB の直接読み出しが 50 MB/s → 37 MB/s。`omvm-init` が中継を起動した後に `/dev/vsock` が現れ、停止要求がゲストに届かなかった |
| libkrun 2.0 の virtio-blk の並列読み出し | 入れ子の KVM 上の Linux で `start` は変わらなかった（3,203 ms と 3,217 ms） |
| x86_64 で invariant TSC を公開し、ゲストのクロックソースを `kvm-clock` から `tsc` にする | `start` も、ゲスト内の `clock_gettime`（約 30 ns）も変わらなかった |
| 起動済みの VM の `ssh.sock` を `ProxyUseFdpass` で OpenSSH に直接渡す | Apple M2 で `cp` 256 MiB はホストから VM が 796 → 794 ms、逆が 570 → 550 ms（各6回の中央値）。ばらつきが大きい |
| Docker の停止フックと `sync -f /home` を並行して実行する | Apple M2 で `/home/ubuntu` に 256 MiB 書いた直後の `stop` が 226 → 228 ms（各8回の中央値） |
