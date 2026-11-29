# ネットワーク

[English](../network.md) | 日本語

ホストとゲストは2種類の経路でつながる。

- virtio-net：ゲストの IP ネットワーク。外部への通信と `-p` のポート転送に使う。
- vsock：ホストとゲストの間だけの経路。SSH、停止の要求、ディスクの凍結、SSH エージェント、ホストアクションに使う。

## virtio-net

```text
ゲスト                     ワーカー（omvm __worker）              ホスト
eth0 ─ virtio-net ─ libkrun ─ Unix ソケットペア ─ passt / libslirp ─ 通常のソケット ─ 外部
```

libkrun はゲストが送った Ethernet フレームを Unix ソケットに書く。反対側の user-mode NAT がフレームを解釈し、ホストの通常の TCP/UDP ソケットで通信を中継する。

| | Linux | macOS |
| --- | --- | --- |
| NAT | passt（子プロセス） | libslirp（ワーカー内のスレッド） |
| ソケット | ストリーム | データグラム |
| 実装 | `src/vmm/passt.rs` | `src/vmm/slirp.rs` |

passt はワーカーが持つソケットの EOF で終わるので、ワーカーが強制終了されても残らない。libslirp はワーカーと一緒に終わる。

### アドレス

どちらの NAT でも、QEMU の user-mode と同じ固定の IPv4 アドレスを使う。値は `src/vmm/mod.rs` で定義し、ワーカーが `/omvm-init` の先頭に書き込む。

| | アドレス |
| --- | --- |
| ゲスト | 10.0.2.15/24 |
| ゲートウェイ | 10.0.2.2 |
| DNS | 10.0.2.3（ホストのリゾルバーに転送） |

MTU は両方の NAT が対応する最大値の 65520。1500 では NAT のフレームごとの処理が TCP のスループットを制限する。

`/omvm-init` が DHCP を使わずに `eth0` とデフォルトルート、`/etc/resolv.conf` を設定する。IPv6 は使わない。

ゲートウェイのアドレスはホストの loopback に変換しない（passt の `--no-map-gw`、libslirp の `disable_host_loopback`）。ゲストからホストの `127.0.0.1` で待ち受けるサービスには届かない。

### ポート転送

`-p HOST:GUEST` は、ホストの `127.0.0.1:HOST` への TCP 接続をゲストの `GUEST` 番に転送する。他のホストからは接続できない。passt では `-t`、libslirp では `slirp_add_hostfwd` で設定する。

## vsock

libkrun はゲストの vsock ポートをホストの Unix ソケットにつなぐ。ゲストからはホストが CID 2 に見える。ゲスト側の中継には socat を使う。

| ポート | ホストのソケット | 接続する側 | 用途 |
| --- | --- | --- | --- |
| 22 | `<VM>/ssh.sock` | ホスト | SSH。ゲストの socat が `127.0.0.1:22` の sshd に中継する |
| 6002 | `<VM>/ctl.sock` | ホスト | 停止の要求 |
| 6003 | `<VM>/freeze.sock` | ホスト | イメージ保存のための `overlay.img` の凍結 |
| 6001 | `SSH_AUTH_SOCK` | ゲスト | SSH エージェント（`--ssh-agent`）。ゲストの `/run/ssh-agent.sock` から中継する |
| 6004 | `<VM>/action.sock` | ゲスト | ホストアクション（`--actions`） |

ホストが接続する側のソケットは libkrun が作る。ゲストが接続する側は、既存のソケット（SSH エージェント、ワーカーのホストアクション用サーバー）につなぐ。

停止と凍結でのゲスト側の動きは [filesystem.md](filesystem.md) にある。

SSH は vsock を通るので、VM ごとにポートを割り当てずに済む。ホストの `ssh` は `ProxyCommand`（`omvm __proxy`）で `ssh.sock` につなぐ。
