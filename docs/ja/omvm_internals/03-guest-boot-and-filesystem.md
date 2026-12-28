# 第3章 ゲストのブートストラップと階層化ファイルシステム — `guest/omvm-init`

[English](../../omvm_internals/03-guest-boot-and-filesystem.md) | 日本語

前章でワーカープロセスが `libkrun` に構成を渡し、ゲストカーネルを起動しました。本章では、ゲストのユーザー空間で最初に実行されるスクリプト `guest/omvm-init` の処理を追跡します。

一般的な Linux ディストリビューションでは、起動時に initramfs（初期 RAM ディスク）が展開され、`systemd` と `udev` が立ち上がり、多数のサービスユニットを解決しながらシステムを初期化します。しかし、それには数秒の時間がかかります。`omvm` は `systemd` を使わず、1本のシェルスクリプト `guest/omvm-init` だけでディスクのマウント、OverlayFS の構築、ネットワークの設定、SSH デーモンの起動、そして安全なシャットダウンまでを数十ミリ秒で完結させています。

## 3.1 周辺知識：OverlayFS、マウント名前空間、`pivot_root`

コードを読む前に、Linux カーネルのファイルシステム機能に関する3つの重要概念を確認しておきましょう。

### 1. OverlayFS（重ね合わせファイルシステム）

OverlayFS は、複数のディレクトリを上下に重ねて1つのディレクトリツリーとして見せるファイルシステムです。コンテナ（Docker など）のレイヤ構造でも広く使われています。

- 下層（`lowerdir`）：読み取り専用のディレクトリです。`omvm` では Ubuntu Base と OpenSSH・socat が入った `base.img` のマウントポイント（`/run/omvm/lower`）がここにあたります。下層のファイルはどれだけ参照されても一切変更されません。
- 上層（`upperdir`）：読み書き可能なディレクトリです。`omvm` では `overlay.img` 内の `/run/omvm/disk/upper` がここにあたります。
- 作業用ディレクトリ（`workdir`）：OverlayFS が内部でアトミックなファイル操作を行うために使う空ディレクトリで、`upperdir` と同じファイルシステム上に置く必要があります（`/run/omvm/disk/work`）。
- 統合ビュー（`merged`）：下層と上層を合成した結果が見えるマウントポイントです（`/run/omvm/root`）。

ゲスト内のプロセスが下層にあるファイル（たとえば `/etc/passwd`）を読み取るだけなら、下層のファイルがそのまま読まれます。そのファイルを編集して書き込もうとした瞬間、カーネルがファイルを下層から上層へ自動的にコピーし（これを「コピーアップ：copy-up」と呼びます）、上層側のファイルを書き換えます。下層のファイルを削除した場合は、上層に「削除されたことを示す特殊な印（whiteout）」が記録されます。

この仕組みにより、すべての VM で読み取り専用の `base.img` を共有しながら、VM ごとの変更差分だけを `overlay.img` に綺麗に分離して保持できます。

### 2. マウント名前空間（Mount Namespace）と伝播属性

Linux のプロセスは「どのファイルシステムがどこにマウントされているか」というマウントテーブル（マウント名前空間）を持っています。`unshare -m` コマンドを実行すると、現在のマウントテーブルをコピーした新しい独立したマウント名前空間を作成し、その中で後続のコマンドを実行できます。

ただし、Linux のマウントには「マウントの伝播（propagation）」という性質があります。親マウントが `shared`（共有）属性になっていると、新しい名前空間側で行ったマウントやアンマウントが元の名前空間にも伝播してしまいます。これを防いで完全に独立させるおまじないが、スクリプト冒頭に出てくる `mount --make-rprivate /`（ルート以下のすべてのマウントを再帰的に `private` に変更する）です。

### 3. `chroot` と `pivot_root` の違い

新しいルートディレクトリ（`/run/omvm/root`）が準備できたあと、どうやってそこを `/` に切り替えるでしょうか。よく知られているコマンドは `chroot` ですが、`omvm-init` では `chroot` ではなく `pivot_root` を使っています。コメントにもその明確な理由が書かれています。

- `chroot` は、プロセスが認識する「パス名の先頭（`/`）」を変更するだけです。カーネルのマウントツリーの頂点（本当のルート）には、起動時の `virtio-fs` がそのまま居座り続けます。その結果、ゲスト内で Docker コンテナを起動し、`docker exec` のように `/proc/<pid>/ns/mnt` を経由してマウント名前空間に入り直す操作を行うと、プロセスが OverlayFS の外（起動用ルート）に飛び出してしまう不具合が起きます。
- `pivot_root new_root put_old` は、現在のマウント名前空間における「マウントツリーの頂点そのもの」を `new_root` に入れ替え、古いルートを `put_old`（たとえば `new_root/mnt`）の下に移動させます。その後、`umount -l /mnt`（遅延アンマウント）で古いルートを切り離せば、マウントツリーの頂点が名実ともに Ubuntu の OverlayFS になります。

## 3.2 2段階のルート構成とプロセスの階層

ゲストが起動したときのプロセスとマウント名前空間の階層を図にまとめます。

```mermaid
graph TD
    subgraph BootNS["起動時のマウント名前空間 (/ は virtio-fs の <VM>/root)"]
        PID1["PID 1: libkrun の内蔵 init"]
        OuterInit["外側の /omvm-init<br/>(ディスクマウント・停止待機・クリーンアップ)"]
        Relays["socat リレー群 (chroot /run/omvm/lower)<br/>・vsock:22 → 127.0.0.1:22 (SSH)<br/>・vsock:6002 → kill -USR1 (停止)<br/>・vsock:6003 → fsfreeze /mnt (凍結)"]
    end

    subgraph WorkloadNS["ワークロードのマウント名前空間 (unshare -m + pivot_root 後、/ は OverlayFS)"]
        Sshd["/usr/sbin/sshd (メインプロセス)"]
        AgentRelay["socat (/run/ssh-agent.sock → vsock:2:6001)"]
        StartHooks["/etc/omvm/start.d/* (dockerd 等)"]
    end

    PID1 --> OuterInit
    OuterInit --> Relays
    OuterInit -->|unshare -m & pivot_root| Sshd
    Sshd -.->|services 経由で起動時のみ| AgentRelay
    Sshd -.->|services 経由で起動時のみ| StartHooks
```

ここで非常に重要な設計上のポイントは、「外側の `/omvm-init` と `socat` リレー群は、ユーザーが触れる Ubuntu のルート（OverlayFS）の外にとどまり続ける」という点です。

外側の `/omvm-init` は起動用の `virtio-fs`（読み取り専用）上で動き、`socat` リレーは `base.img`（読み取り専用）に `chroot` して動きます。そのため、たとえゲスト内のユーザーや AI エージェントが誤って Ubuntu 側の `/usr` や `/bin/sh`、`sshd` を壊したり削除したりしても、ホストからの停止要求（`ctl.sock`）やイメージ保存時の凍結要求（`freeze.sock`）は影響を受けずに確実に動作します。

## 3.3 起動の前半：並行マウントとネットワーク設定

それでは `guest/omvm-init` の実装を上から順に見ていきましょう（前半の関数定義と `services` ブロックは後ほど呼び出される箇所で解説します）。まず、関数定義の後にある、起動時に最初に実行される処理です。

```sh
# guest/omvm-init
# No bootstrap writes to the host's shared boot tree, even for scratch dirs.
echo 'omvm-init: mounting the root overlay' >&2
mount --make-rprivate /
mount -t tmpfs -o mode=0755 tmpfs /run
mkdir -p "$root" "$lower" "$disk" "$scratch" "$stage/storage"
trap cleanup EXIT
# Overlap all three disk mounts and network/device setup.
mount -t ext4 -o ro "LABEL=$BASE_LABEL" "$lower" &
base=$!
mount -t ext4 -o discard "LABEL=$STORAGE_LABEL" "$stage/storage" &
storage=$!
```

1. 標準エラー出力に `omvm-init: mounting the root overlay` と出力します。第5章で見るように、ホストの `omvm start` は `console.log` を監視しており、`omvm-init: ` で始まる行を見つけるとリアルタイムにユーザーの端末に表示します。
2. `/run` にメモリ上のファイルシステム `tmpfs` をマウントし、ステージング用のディレクトリ群（`STAGE=/run/omvm` 配下の `root`、`lower`、`disk`、`scratch`、`storage`）を作ります。これにより、ホスト側の `<VM>/root/` には一切書き込みを行いません。
3. 3つの ext4 ディスクのマウントと、デバイス・ネットワーク設定を `&`（バックグラウンドジョブ）で並列に走らせます。1回の `mount` や `ip` コマンドは数ミリ秒かかりますが、これらを重ね合わせることでブート時間を短縮しています。なお、書き込み可能なディスク（`storage` と `overlay`）には `-o discard` オプションを付けています。これにより、ゲスト内でファイルを削除したときに TRIM（破棄通知）が `libkrun` に伝わり、ホスト側のスパースファイルのブロックが解放されてホストの空き容量が戻ります。

並行して走るデバイス・ネットワーク設定ブロックを見てみましょう。

```sh
# guest/omvm-init
{
    ln -s /proc/self/fd/0 /dev/stdin
    ln -s /proc/self/fd/1 /dev/stdout
    ln -s /proc/self/fd/2 /dev/stderr
    chmod 666 /dev/fuse /dev/net/tun
    mount -o remount,gid=5,mode=620 /dev/pts
    ip link set lo up
    if [ -n "${ADDRESS:-}" ]; then
        ip link set dev eth0 mtu "$MTU" up
        ip addr add "$ADDRESS" dev eth0
        ip route add default via "$GATEWAY"
    fi
    # Private networks: a NIC per network, known by its MAC, with only its own subnet's route.
    if [ -n "${NET_IFACES:-}" ]; then
        printf '%s' "$NET_IFACES" | while read -r mac address; do
            for dev in /sys/class/net/*; do
                IFS= read -r cur_mac < "$dev/address" || continue
                [ "$cur_mac" = "$mac" ] || continue
                ip link set dev "${dev##*/}" mtu "$MTU" up
                ip addr add "$address" dev "${dev##*/}"
            done
        done
    fi
} &
devices=$!
```

`systemd` や `udev` が動かないため、`/dev/stdin` などのシンボリックリンク作成や `/dev/fuse`、`/dev/net/tun` のパーミッション設定、仮想端末 `/dev/pts` の再マウント（`gid=5` は Ubuntu の `tty` グループ）をここで行っています。

ネットワーク設定では、DHCP クライアント（`dhclient` など）を使いません。DHCP を使うとパケットの往復で数十ミリ秒を要しますが、ホストのワーカーが変数 `$ADDRESS`（既定で `10.0.2.15/24`）と `$GATEWAY`（`10.0.2.2`）を直接埋め込んでいるため、`ip addr add` と `ip route add` だけで即座に設定が完了します。プライベートネットワークの NIC（`NET_IFACES`）についても、`/sys/class/net/*/address` をシェル組み込みの `read` で読み取り、MAC アドレスが一致したインターフェースに IP アドレスと MTU（`65520`）を設定します。

## 3.4 SSH リレーの早期起動と OverlayFS の構築

続いて `overlay.img` のマウントと、`base.img` のマウント完了待ち（`wait "$base"`）を行い、すぐに SSH の `socat` リレーを起動します。

```sh
# guest/omvm-init
overlay=1
if ! mount -t ext4 -o discard "LABEL=$OVERLAY_LABEL" "$disk"; then
    [ -n "${RESCUE:-}" ]
    overlay=
fi
wait "$base"
relay -b 262144 "VSOCK-LISTEN:$SSH_PORT,fork,backlog=128" \
    TCP4:127.0.0.1:22,nodelay,forever,interval=0.001

if [ -n "${RESCUE:-}" ]; then
    echo 'omvm-init: rescue mode: changes to / are discarded; the VM system is at /rescue' >&2
    mount -t tmpfs -o mode=0755 tmpfs "$scratch"
    mount_root "$scratch" "$root"
    mkdir "$root/rescue"
    if [ -n "$overlay" ]; then mount_root "$disk" "$root/rescue"; fi
    layer=$scratch
else
    mount_root "$disk" "$root"
    layer=$disk
fi
```

ここで `relay` 関数は `chroot "$lower" /usr/bin/socat "$@" </dev/null &` を実行します。渡しているオプションには、これまでのパフォーマンス計測とバグ修正の知見が詰まっています。

- `-b 262144`：`socat` のデータ転送バッファサイズを既定の 8 KiB から 256 KiB に拡大しています。これにより、`omvm cp` などの大容量転送速度が約3倍向上します。
- `backlog=128`：既定の接続待ちキュー（backlog）である 5 のままだと、多数の SSH 接続が同時に来たときに接続がリセットされてしまうため 128 に増やしています。
- `nodelay`：TCP_NODELAY を有効にし、Nagle アルゴリズムによる SSH ハンドシェイク時の数ミリ秒〜数十ミリ秒の遅延を防ぎます。
- `forever,interval=0.001`：この時点ではまだ `sshd` は起動していません。しかし、先に `VSOCK-LISTEN:22` を開いておき、ホストからの接続プローブを受け付けた状態で `127.0.0.1:22` への接続を 1 ミリ秒間隔でリトライ（`forever`）し続けます。こうすることで、`sshd` がポートを開いた瞬間に1ミリ秒以内の遅延で接続が成立します。

続いて `mount_root` 関数が呼ばれます。

```sh
# guest/omvm-init
mount_root() {
    mkdir -p "$1/upper" "$1/work" "$2"
    mount -t overlay -o "lowerdir=$lower,upperdir=$1/upper,workdir=$1/work,index=off" overlay "$2"
    # devpts, shm and cgroup2 come along with the recursive binds.
    for fs in dev proc sys; do mount -o rbind "/$fs" "$2/$fs"; done
}
```

通常起動では `$disk`（`overlay.img`）を上層として `$root`（`/run/omvm/root`）に OverlayFS をマウントします。一方、`--rescue`（レスキューモード）で起動した場合は、メモリ上の `tmpfs`（`$scratch`）を上層にしたまっさらな環境を `/` にマウントし、壊れた VM 本来のルートは `/rescue` にマウントします。これにより、ユーザーが誤って `overlay.img` 上の `/etc/passwd` や `/usr/sbin/sshd` を壊して起動不能になった場合でも、`omvm start NAME --rescue` で起動して `sudo chroot /rescue ...` で修復できるようになっています。

## 3.5 `pivot_root` 前のステージング準備と `/etc/resolv.conf` の管理

`pivot_root` で Ubuntu 側に切り替わる前に、起動用ルートの軽量な BusyBox を使って `/run`、`/tmp`、SSH 鍵、`sshd_config`、ホストアクションのクライアントを準備します。Ubuntu 26.04 の `coreutils`（Rust 製の uutils マルチコールバイナリ、約 10 MB）を初回実行する際の約 3 ミリ秒のコストすら避けるため、また多くの処理をシェルの組み込みコマンド（`printf` やリダイレクト）だけで済ませるための工夫です。

この中で特に興味深いのが `/etc/resolv.conf`（DNS 設定）の更新ロジックです。

```sh
# guest/omvm-init
resolv_conf=$root/etc/resolv.conf
record=$layer/resolv.conf
resolv=
{ IFS= read -r line && ! { IFS= read -r rest || [ -n "$rest" ]; } && resolv=$line; } 2>/dev/null <"$resolv_conf" || :
written=
if [ -e "$record" ]; then
    IFS= read -r written <"$record" || :
elif [ -n "${DNS:-}" ] && [ "$resolv" = "nameserver $DNS" ] && [ ! -L "$resolv_conf" ]; then
    written=$resolv
fi
recorded=$written
if [ -n "${ADDRESS:-}" ]; then
    if [ -L "$resolv_conf" ]; then
        # An absolute link leads to its target only in the guest's root. systemd-resolved's
        # leads into /run, which starts empty.
        # shellcheck disable=SC2016 # Expanded by the guest's shell.
        chroot "$root" /bin/sh -c 'file=$(readlink -m /etc/resolv.conf)
            mkdir -p "$(dirname "$file")" && printf "nameserver %s\n" "$1" >"$file"' omvm-init "$DNS"
    elif [ "$resolv" != "nameserver $DNS" ]; then
        printf 'nameserver %s\n' "$DNS" >"$resolv_conf"
        written="nameserver $DNS"
    fi
elif [ -n "$resolv" ] && [ "$resolv" = "$written" ] && [ ! -L "$resolv_conf" ]; then
    busybox rm "$resolv_conf"
    written=
fi
if [ ! -e "$record" ] || [ "$written" != "$recorded" ]; then
    printf '%s\n' "$written" >"$record"
fi
```

なぜ単に `echo "nameserver $DNS" > /etc/resolv.conf` と書かないのでしょうか。理由は3つあります。

1. 不要なコピーアップの防止：もしすでに `/etc/resolv.conf` の中身が `nameserver 10.0.2.2` と一致しているなら、ファイルを書き直さないことで OverlayFS の上層への不要な書き込みを避けます。
2. シンボリックリンクへの対応：もしゲスト内で `/etc/resolv.conf` が絶対パス（たとえば `/run/...` や `/var/...`）へのシンボリックリンクになっていた場合、`pivot_root` 前の起動用ルートから直接 `>"$resolv_conf"` とリダイレクトすると、リンク先がゲストの `$root` 内ではなく起動用ルート側（読み取り専用）に解決されてしまいエラーになります。そのため `[ -L "$resolv_conf" ]` のときは `chroot "$root"` してゲストのルート基準で書き込みます。
3. ユーザー設定の尊重と `--no-nat` 時の正確な削除：ユーザーが NAT 付きで作成した VM を後から `omvm update --no-nat` で NAT 無効に変えた場合、`omvm` が書いた `nameserver 10.0.2.2` が残っていると、存在しない DNS サーバーへ問い合わせに行ってタイムアウト待ちが発生してしまいます。そのため NAT 無効時には `omvm` が書いた `/etc/resolv.conf` を消したいのですが、もしユーザーが独自に `/etc/resolv.conf` を編集していた場合やシンボリックリンクにしていた場合にそれを勝手に消してはなりません。そこで、OverlayFS の外（`$layer/resolv.conf`、すなわち `overlay.img` の直下）に「`omvm` が最後に書き込んだ行」を記録しておき、現在のファイルがシンボリックリンクではなくその記録と完全一致するときだけ削除するようになっています。

続いて、SSH の鍵やホストアクションのコマンド、そして `sshd_config` を `/run/omvm`（ゲストから見た `/run/omvm`、実体は tmpfs 上）に書き出します。

```sh
# guest/omvm-init
umask 022
printf '%s\n' "$AUTHORIZED_KEY" > "$stage_root/authorized_keys"
(umask 077 && printf '%s\n' "$HOST_KEY" > "$stage_root/ssh_host_ed25519_key")
session_env=LANG=C.UTF-8
if [ -n "${ACTION_CLIENT:-}" ]; then
    mkdir "$stage_root/bin"
    for name in omvm-action $ACTION_NAMES; do
        printf '%s\n' "$ACTION_CLIENT" > "$stage_root/bin/$name"
    done
    chmod 755 "$stage_root/bin"/*
    printf '%s' "$ACTION_USAGE" > "$stage_root/usage"
    session_env="$session_env PATH=$PATH:$stage/bin"
fi
if [ -n "${AGENT_PORT:-}" ]; then
    session_env="$session_env SSH_AUTH_SOCK=/run/ssh-agent.sock"
fi
```

これらをすべて `/run/omvm`（tmpfs）上に置くことで、VM の秘密鍵やホストアクションの一覧が `overlay.img` に一切書き込まれません。そのため、`omvm image create` で VM のディスクをイメージとして保存し、そこから別の VM を作っても、前の VM のホスト鍵や設定が混入しないクリーンな構造になっています。

## 3.6 `pivot_root` とサービスの起動、停止・凍結リレー

すべての準備と並行ジョブ（`wait "$storage"`、`wait "$devices"`）が終わると、いよいよ `unshare -m` と `pivot_root` で新しいマウント名前空間に入り、`sshd` を起動します。

```sh
# guest/omvm-init
if [ -n "${AGENT_PORT:-}" ] || hosts_pending "$root" || has_hooks "$root/etc/omvm/start.d"; then
    # shellcheck disable=SC2016 # Expanded by the new shell.
    unshare -m sh -c 'cd "$1" && pivot_root . mnt && umount -l /mnt && exec sh /proc/self/fd/8 services' \
        omvm-init "$root" 8</omvm-init &
else
    echo 'omvm-init: starting sshd' >&2
    # shellcheck disable=SC2016 # Expanded by the new shell.
    unshare -m sh -c 'cd "$1" && pivot_root . mnt && umount -l /mnt && exec /usr/sbin/sshd -D -e -f "$2"' \
        omvm-init "$root" "$stage/sshd_config" &
fi
workload=$!
```

ここでも高速化のための分岐が行われています。

- もし SSH エージェント転送（`AGENT_PORT`）、プライベートネットワークの `/etc/hosts` 更新（`hosts_pending`）、`/etc/omvm/start.d` の起動フック（`has_hooks`）のいずれも存在しない最小構成の VM であれば、`pivot_root` した直後にシェルを介さず直接 `exec /usr/sbin/sshd` を実行します。
- いずれかが必要な場合のみ、ファイルディスクリプタ 8 番（`8</omvm-init`）として開いておいた自分自身のスクリプトを `exec sh /proc/self/fd/8 services` で呼び出します（`pivot_root` して `umount -l /mnt` した後には新しいルート上に `/omvm-init` というファイルは存在しないため、FD 8 番経由で渡しています）。なお、`has_hooks` ではフックが絶対パスのシンボリックリンクとして登録されている場合も考慮し、`[ -x "$hook" ] || [ -L "$hook" ]` で検査して実際の実行可否は `pivot_root` 後のルートで再度チェックするようになっています。

`services` ブロックでは、`/etc/hosts` の更新、SSH エージェント用 `socat` の起動、そして `start.d` フックのバックグラウンド実行を行ったあと、最後に `exec /usr/sbin/sshd -D -e -f "$stage/sshd_config"` に置き換わります。

注目したいのは `start.d` フックの実行タイミングです。

```sh
# guest/omvm-init (services ブロック内)
    if has_hooks /etc/omvm/start.d; then
        (
            exec 9>"$stage/setup.lock" </dev/null
            flock 9
            until [ -e /run/sshd.pid ]; do sleep 0.01; done
            cd /root
            for hook in /etc/omvm/start.d/*; do
                [ -x "$hook" ] || continue
                "$hook" 9>&- || echo "$hook failed" >&2
            done
        ) 2>&1 | progress &
    fi
```

`until [ -e /run/sshd.pid ]; do sleep 0.01; done` によって、`sshd` がポートの待ち受けを開始して PID ファイルを作るまでフック（`dockerd` の起動など）の実行を待たせています。もし `sshd` と同時に重い `dockerd` を走らせると、1 vCPU のゲスト内で CPU の奪い合いが起き、`sshd` が応答するまでの時間（＝ユーザーが体感する `omvm start` の完了時間）が遅くなってしまうからです。また、フックを実行するときに `/run/omvm/setup.lock` を保持するため、起動直後にユーザーが実行した `omvm run` スクリプトが `start.d` フックの完了前に競合して走ることも防がれます（フックから起動されるデーモン自体にロック FD が継承されないよう、`"$hook" 9>&-` で FD 9 を閉じています）。

そして外側の `/omvm-init` では、`workload`（`sshd`）をスポーンした後に、停止用（`CONTROL_PORT`）と凍結用（`FREEZE_PORT`）のリレーを起動して `wait "$workload"` で待機に入ります。

```sh
# guest/omvm-init
trap stop USR1
relay "VSOCK-LISTEN:$CONTROL_PORT,fork" "SYSTEM:kill -USR1 $$ && echo ok"
if [ -n "$overlay" ]; then
    mount -o bind "$disk" "$lower/mnt"
    relay "VSOCK-LISTEN:$FREEZE_PORT,fork" "SYSTEM:trap true PIPE; fsfreeze -f /mnt || exit; \
echo frozen; read -r _; fsfreeze -u /mnt && echo thawed"
fi
wait "$workload"
```

## 3.7 シャットダウン処理とマウント名前空間によるプロセス特定

ホストから `omvm stop` が実行されると、`ctl.sock`（`CONTROL_PORT` = 6002）に接続が入り、リレーが外側の `/omvm-init`（`$$`）に `SIGUSR1` を送り、`ok` と応答します。すると `stop` トラップ関数が呼ばれ、`exit 0` によって `EXIT` トラップの `cleanup` 関数が走ります。

```sh
# guest/omvm-init
workload_pids() {
    # Shell tests only: forking per process makes each scan slow during shutdown.
    pids=
    for proc in /proc/[0-9]*; do
        # Kernel threads such as kdevtmpfs have no executable and never exit.
        [ -e "$proc/exe" ] || continue
        [ "${proc##*/}" = 1 ] || [ "$proc/ns/mnt" -ef "/proc/$$/ns/mnt" ] || pids="$pids ${proc##*/}"
    done
}
```

シャットダウン時に「どのプロセスに `SIGTERM` / `SIGKILL` を送るべきか」を判定するこの `workload_pids` 関数は非常に巧妙です。

1. `ps` コマンドやサブシェルを一切使わず、シェルのグロブ `/proc/[0-9]*` と組み込みの `[` テストだけで走査します（プロセスごとに fork するとシャットダウンが数十ミリ秒遅くなるため）。
2. カーネルスレッドは `/proc/<pid>/exe` のリンク先が存在しないため、`[ -e "$proc/exe" ]` で除外できます。
3. `[ "$proc/ns/mnt" -ef "/proc/$$/ns/mnt" ]`（2つのファイルが同じデバイス・同じ inode であるかを調べる `-ef` 演算子）を使って、「外側の `/omvm-init`（`$$`）と同じマウント名前空間にいるプロセス」を除外します。

ワークロード（`sshd`、ログインシェル、ユーザープロセス、さらに Docker コンテナ内のプロセス）はすべて `unshare -m` された別のマウント名前空間（またはそこからさらに派生した名前空間）で動いているため、この条件だけで外側の `/omvm-init` 自身や `PID 1` を傷つけることなく、ゲスト内の全ワークロードプロセスを漏れなく捕捉して終了させることができます。

すべてのプロセスが終了したあと、最後に `/proc/self/mountinfo` を読んでステージング領域（`/run/omvm/*`）のマウントポイントを逆順（子マウントが先）に並べ、1回の `umount $paths` でまとめてアンマウントします。`umount` が成功すればカーネルが ext4 のバッファとジャーナルを綺麗にフラッシュするため、時間のかかる `sync` コマンドの実行すら省略して即座に VM の電源を切ることができます。
