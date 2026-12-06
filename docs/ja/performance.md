# パフォーマンス

[English](../performance.md) | 日本語

omvm の高速化について、採用した施策とそのトレードオフ、試して採用しなかったものを記録します。特に断りがなければ、数値は Apple M5・macOS・libkrun 1.19.8 での計測値です。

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

## v0.4.0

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

新しい VM の `create` は VM ディレクトリに `omvm` をリンクし、macOS は最初の exec に約20 ms かかることがあります（`create --no-image` が 135 ms → 155 ms）。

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
| Docker の停止フックでの dockerd の終了確認を 50 ms から 10 ms 間隔にする | 中央値は変わらず（58 ms）。時間の大半は dockerd 自身の停止処理 |
| `rcu_expedited`、`pci=off`、`acpi=off`、`ia32_emulation=0` などのカーネルパラメータ | 短縮なし、またはばらつきの範囲内 |
| `CONFIG_DEFERRED_STRUCT_PAGE_INIT` | 短縮なし。処理が後に移るだけ |
| virtio-fs の DAX、free page reporting の無効化 | 短縮なし |
| ゲストのバイナリの先読み | 約1 ms |
| SSH のプロキシで、SSH が読まない間だけの `poll` ではなく読み取りスレッドを使う | `omvm cp` 256 MiB の VM からホストへのコピーが 373 ms → 405 ms |
| ゲストのディスクの `read_ahead_kb` を下げる | 約78 ms 遅くなった。書き込み自体が遅い |
| メモリを 128〜512 MiB にする、vCPU を2にする | 一貫した短縮なし。2 vCPU は遅くなった |
| `MADV_POPULATE_WRITE` の2スレッド化、`TCP_QUICKACK` | 短縮なし |
| Linux で passt の代わりに libslirp を使う | 入れ子の KVM 上で TCP で 2 GiB を送ると、ゲストからホストへが 717 → 189 MB/s、`-p` 経由のホストからゲストへが 285 → 195 MB/s、`-p` 経由のゲストからホストへが 728 → 236 MB/s。ソケットバッファを大きくしても変わらなかった |
