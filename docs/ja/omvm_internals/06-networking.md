# 第6章 ネットワークの全体像とプライベートネットワーク — `src/vmm/nat.rs`, `src/vmm/lan.rs`, `src/network/`

[English](../../omvm_internals/06-networking.md) | 日本語

仮想マシンが外部のインターネットからパッケージを取得したり、ホスト上のブラウザからゲスト内の Web サーバーにアクセスしたり、あるいは複数の VM 同士（たとえば `web` と `db`）で通信したりするにはネットワークが必要です。

従来の仮想化ソフトでは、ホスト OS のカーネルに仮想ブリッジや TAP デバイスを作成するか、外部のネットワークプロキシ（`gvproxy` や `passt` など）をインストールする必要がありました。しかし、TAP デバイスやブリッジの作成にはホストの `root` 権限が必要になり、外部プロキシは数十〜百数十 MiB の常駐メモリを消費します。

`omvm` は一般ユーザー権限だけで、常駐デーモンも外部プロキシ実行ファイルも一切使わずに、すべてのネットワーク機能を単一バイナリ内で完結させています。本章では、ネットワーク機能の全体像と NAT 子プロセス（`omvm __nat`）のライフサイクル管理（`src/vmm/nat.rs`）、そしてワーカープロセス同士が直接イーサネットフレームを交換するプライベートネットワーク（`src/network/`、`src/vmm/lan.rs`）を解説します（組み込み NAT スタック自体の内部実装は次章で詳しく解説します）。

## 6.1 周辺知識：ユーザーモード NAT、Unix データグラムソケット、ジャンボフレームと TSO

### 1. ユーザーモード NAT（User-mode Networking）

ゲスト OS の仮想 NIC（`virtio-net`）から送出されたイーサネットフレーム（L2 フレーム）を、ホストのカーネルのネットワークスタックに直接流し込むのではなく、一度ユーザー空間のプログラム（`omvm __nat`）で受け取る方式を「ユーザーモード NAT」と呼びます。

`omvm __nat`（`crates/omvm-nat`）は、ゲストから届いたイーサネットフレームを解釈して TCP コネクションや UDP・ICMP パケットを終端し、ホスト上の通常の非特権ソケット（`TcpStream`、`UdpSocket`、非特権 ICMP ソケット）を使って外部と通信します。ホスト OS から見れば、`omvm __nat` が普通のアプリケーションとして通信しているだけに見えるため、`root` 権限もファイアウォール設定（iptables / nftables / pf）の変更も一切不要です。

### 2. Unix データグラムソケット（`AF_UNIX`, `SOCK_DGRAM`）

プロセス間通信で使われる Unix ドメインソケットには、TCP のようなバイトストリーム型（`SOCK_STREAM`）と、UDP のようなデータグラム型（`SOCK_DGRAM`）の2種類があります。

イーサネットフレームをプロセス間でやり取りする場合、`SOCK_STREAM` を使うとメッセージの境界（どこからどこまでが1つのフレームか）が失われるため、先頭にフレーム長ヘッダを付けて分割・結合する処理が必要になります。一方、`SOCK_DGRAM`（Unix データグラムソケット）を使えば、1回の `send` / `sendto` が必ず1回の `recv` / `recvfrom` に対応し、1つのイーサネットフレームを1つのデータグラムとしてそのまま受け渡すことができます。

`libkrun` の `krun_net_device_new_unixgram_fd` は、まさにこの Unix データグラムソケットのファイルディスクリプタを受け取って `virtio-net` デバイスに接続する API です。

ただし、macOS において Unix データグラムソケットを使う際には重大な落とし穴があります。macOS のカーネルは、`AF_UNIX` データグラムソケットの既定の受信バッファサイズ（`SO_RCVBUF`）をわずか 4 KiB、送信バッファサイズ（`SO_SNDBUF`）を 2 KiB 程度にしか設定しません。これでは大きなフレームを送ることすらできず、また TCP のバースト送信が起きた瞬間にバッファが溢れてフレームがドロップしてしまいます。そのため、`src/sys.rs` の `datagram_pair` と `set_datagram_buffers` では、ソケットを作成した直後に必ず送信バッファを 1 MiB、受信バッファを 4 MiB に拡大しています。

```rust
// src/sys.rs
/// The libkrun NIC and its peer both carry jumbo Ethernet frames.
pub fn datagram_pair() -> io::Result<(UnixDatagram, UnixDatagram)> {
    let (a, b) = UnixDatagram::pair()?;
    set_datagram_buffers(&a)?;
    set_datagram_buffers(&b)?;
    Ok((a, b))
}

pub fn set_datagram_buffers(socket: &impl AsRawFd) -> io::Result<()> {
    set_buffer(socket, libc::SO_SNDBUF, 1 << 20)?;
    set_buffer(socket, libc::SO_RCVBUF, 4 << 20)
}
```

### 3. ジャンボ MTU（65520）と TSO（TCP Segmentation Offload）

通常のイーサネットの MTU（最大転送単位）は 1500 バイトです。しかし、ホストとゲストの間の通信は物理的な LAN ケーブルを通るわけではなく、メモリ上のデータグラムソケットを通るだけです。MTU が 1500 バイトのままだと、1 GiB のデータを送るのに約 70 万回ものフレーム送受信（システムコールとコンテキストスイッチ）が発生します。

そこで `omvm` は、NAT とプライベートネットワークの両方で MTU を `65520` バイト（16ビット長のイーサネットフレームに収まる最大級のジャンボフレーム）に設定しています。1フレームで約 64 KiB を運べるため、フレームあたりのオーバーヘッドが約 40 分の 1 に激減します。

ここで重要になるのが、第2章の `crates/omvm-libkrun/src/lib.rs` にあった `NET_FEATURES` 定数です。

```rust
// crates/omvm-libkrun/src/lib.rs
/// NET_FEATURE_GUEST_CSUM | NET_FEATURE_GUEST_TSO4 for every NIC: without a TSO feature,
/// the guest's receive buffers hold only 1500-byte frames, and MTUs above 1500 lose them.
const NET_FEATURES: u32 = (1 << 1) | (1 << 7);
```

Linux カーネルの `virtio_net` ドライバは、デバイス側が TSO（TCP Segmentation Offload：`VIRTIO_NET_F_GUEST_TSO4`）などのオフロード機能をサポートしていない場合、受信バッファとして 1500 バイト分の領域しか用意しません。そのため、このフラグを渡さずに MTU だけを 65520 に引き上げると、1500 バイトを超えるパケットがすべて受信側で破棄されてしまいます。`NET_FEATURES` で TSO を有効化することで、ゲストカーネルに 64 KiB 対応の大きな受信バッファを確保させ、NAT でもプライベートネットワークでも 33〜38 Gbit/s（Apple M5 上の実測値）という高速通信を実現しています。

## 6.2 `omvm __nat` 子プロセスの起動とライフサイクル制御（`src/vmm/nat.rs`）

NAT が有効な VM では、ワーカープロセスが自分自身のバイナリを子プロセス `omvm __nat` として起動します。

```text
ゲスト                     ワーカー (omvm __worker)          NAT 子プロセス
eth0 ─ virtio-net ─ libkrun ─ 接続済み Unix データグラムペア ─ omvm __nat ─ 通常のソケット ─ 外部
```

なぜワーカープロセス内のスレッドではなく、独立した子プロセス `omvm __nat` として動かしているのでしょうか。理由は2つあります。

1. ファイルディスクリプタ上限（`RLIMIT_NOFILE`）の分離：
   NAT スタックは最大 1,024 本の同時 TCP/UDP フローや DNS クエリ、ポート転送リスナーのために多数のソケット FD を開きます（`crates/omvm-nat/src/lib.rs` の `flow_limit` で `setrlimit` により上限を引き上げます）。ワーカープロセス（`libkrun`）と FD テーブルを分離することで、お互いの FD 枯渇を防ぎます。
2. 確実なポート解放の追跡（`nat.lease`）：
   第2章で見たとおり、ゲストがシャットダウンすると `libkrun` は `krun_vmm_run_and_exit` の中から直接 `_exit` を呼んでワーカープロセスを終了させます。別プロセスにしておけば、ワーカー終了のパイプ EOF を契機として確実にリスナーを閉じてから `nat.lease` ロックを手放す制御が行えます。

`src/vmm/nat.rs` の実装を見てみましょう。

```rust
// src/vmm/nat.rs
pub struct Pending {
    process: Process,
    ready: PipeReader,
    nic: UnixDatagram,
}

impl Pending {
    /// Attach the NIC once NAT has bound all requested host ports. Keep the guard until VM entry.
    pub fn connect(self, ctx: &mut Context) -> Result<Process> {
        let Pending {
            process,
            mut ready,
            nic,
        } = self;
        let mut fds = [sys::pollfd(ready.as_raw_fd(), libc::POLLIN)];
        let deadline = Instant::now() + START_TIMEOUT;
        while !sys::poll(
            &mut fds,
            Some(deadline.saturating_duration_since(Instant::now())),
        )? {
            if Instant::now() >= deadline {
                return Err(err("timeout starting NAT"));
            }
        }
        if ready.read(&mut [0])? != 1 {
            return Err(err("NAT exited during startup; see worker log"));
        }
        ctx.add_net(nic.into(), MAC)?;
        Ok(process)
    }
}

pub fn launch(vm_dir: &Path, config: &Config, subnet: NatSubnet) -> Result<Pending> {
    wait_for_exit(vm_dir)?;
    let lease = lock::open(&vm_dir.join(LEASE))?;
    match lease.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(err(HELD)),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    let (nic, frames) = sys::datagram_pair()?;
    let (ready, signal) = io::pipe()?;
    let mut command = Command::new(env::current_exe()?);
    command
        .arg("__nat")
        .arg(frames.as_raw_fd().to_string())
        .arg(lease.as_raw_fd().to_string())
        .arg(subnet.guest().to_string())
        .arg(subnet.gateway().to_string())
        .args(config.ports.iter().map(ToString::to_string))
        .args(config.host_ports.iter().map(ToString::to_string))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(signal));
    sys::inherit_fd(&mut command, frames.into());
    sys::inherit_fd(&mut command, lease.into());
    let process = Process {
        child: command.spawn()?,
    };
    Ok(Pending {
        process,
        ready,
        nic,
    })
}
```

そして子プロセス側のエントリポイントが `worker` 関数です。

```rust
// src/vmm/nat.rs
pub fn worker(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    // ... (引数から frames FD, lease FD, guest IP, gateway IP, mappings, host_ports をパース) ...
    // SAFETY: launch transferred ownership of this open descriptor through exec.
    let _lease = unsafe { File::from_raw_fd(lease) };
    // SAFETY: as above.
    let frames = unsafe { UnixDatagram::from_raw_fd(frames) };
    let nat = Nat::new(
        frames,
        Network {
            guest,
            gateway,
            mac: MAC,
            mtu: MTU,
        },
        &mappings,
        &host_ports,
    )?;
    io::stdout().write_all(&[1])?;
    io::stdout().flush()?;
    // `run` consumes NAT, closing its listeners before `_lease` unlocks, including on EOF.
    nat.run(io::stdin().as_fd())?;
    Ok(())
}
```

この親子プロセス間の連携には、一切の無駄がありません。

1. 名前なしソケットペアによる直接接続：
   `sys::datagram_pair()`（内部で `socketpair(AF_UNIX, SOCK_DGRAM)` を呼ぶ）によって、ファイルシステム上にソケットファイルを1つも作らずに接続済みのペア `(nic, frames)` を作り、`frames` の FD を `sys::inherit_fd` で `omvm __nat` に引き継ぎます。`inherit_fd` は `frames` と `lease` の所有権を `command` に移すため、親側は `launch` 関数を抜けた時点で閉じられます。
2. `stdout` パイプによるポートバインド完了の同期：
   もしホスト上で `-p 8080:80` のポート 8080 がすでに他のプロセスに使われていた場合、VM の起動自体を即座に失敗させる必要があります。`omvm __nat` は `Nat::new` ですべてのポート転送リスナーの `bind` に成功したら、`stdout` に1バイト `&[1]` を書き込みます。もし `bind` に失敗すればエラーメッセージを `stderr`（ワーカーの `console.log`）に出して終了するため、親の `Pending::connect` は `ready.read(&mut [0])? != 1`（EOF）を検知して確実に起動エラーとして報告できます。
3. `stdin` パイプと変数宣言順序による確実なポート解放：
   親ワーカーは子プロセスの `stdin` パイプを開いたまま保持します。親ワーカーが終了（`SIGKILL` を含む）すると、`omvm __nat` の `STDIN_FILENO` が読み取り可能（EOF）になり、`nat.run(io::stdin().as_fd())` が `Ok(())` で返ります。このとき、`nat.run(self, ...)` は値渡し（move）で `Nat` インスタンスを消費するため、`run` から抜けた時点で `Nat` が保持していたすべての `TcpListener` / `UdpSocket` が先にクローズされ、そのあとでローカル変数 `_lease` がドロップされて `nat.lease` のロックが解放されます。これにより、「`nat.lease` が解放された時点では、すべての転送ポートが確実に解放済みである」という不変条件が保たれます。

## 6.3 プライベートネットワークの構成と世代管理（`src/network/mod.rs`）

続いて、同じホスト上の VM 同士を繋ぐプライベートネットワークの実装を見ていきましょう。

ユーザーは `omvm network create net1` でネットワークを作成し、`omvm create db --network net1` のように VM を参加させます。この構成情報はすべて `$OMVM_HOME/networks.conf` にテキスト形式で保存されます。

```text
version 1
generation 3
network net1 172.16.0.0/24
member net1 db 172.16.0.1
member net1 web 172.16.0.2
retired net1 172.16.0.3 3
```

### IPv4 アドレスから一意に導出される MAC アドレス

各 VM の NIC には MAC アドレスを割り当てる必要がありますが、`networks.conf` に MAC アドレスを保存する必要はありません。なぜなら、プライベートネットワーク間でサブネットが重複しないことが保証されているため、4バイトの IPv4 アドレス `[a, b, c, d]` から `02:00:a:b:c:d` という6バイトの MAC アドレスを1対1で決定論的に計算できるからです（先頭バイトの `0x02` は、IEEE 802 規格で「ローカル管理アドレス（LAA）かつユニキャスト」を表すビットです）。

```rust
// crates/omvm-sansio-model/src/network.rs
/// The MAC address of the NIC with `ip`: 02:00: and the address's four bytes.
/// Subnets do not overlap, so neither do these.
pub fn mac(ip: Ipv4Addr) -> [u8; 6] {
    let [a, b, c, d] = ip.octets();
    [0x02, 0x00, a, b, c, d]
}
```

### 世代番号（`generation`）と退役アドレス（`Retired`）による名前解決の安全性

プライベートネットワークには DNS サーバーがありません。代わりに、各ゲストの `/etc/hosts` に通信相手の名前（たとえば `172.16.0.1  db.net1.omvm db.omvm`）を書き込みます。

ここで、もし以下の順序で操作が行われたらどうなるか考えてみましょう。

1. `net1` 上に稼働中の `web`（`172.16.0.2`）と停止中の `old-api`（`172.16.0.1`）がいる。`web` の `/etc/hosts` には `172.16.0.1 old-api.omvm` と書かれている。
2. ユーザーが `omvm delete old-api` を実行し、その直後に `omvm create new-api --network net1` を実行する。
3. もし `old-api` が使っていた `172.16.0.1` を即座に `new-api` に再利用してしまうと、もし `web` の `/etc/hosts` の更新がまだ終わっていなかった場合（あるいは SSH 更新がタイムアウトで失敗した場合）、`web` が `old-api.omvm` にアクセスしたつもりの通信が `new-api` に届いてしまいます。

これを防ぐため、`Networks` は設定を変更するたびに `generation`（世代番号）を 1 ずつ増やし、ネットワークから外れた VM のアドレスをその世代番号とともに `retired`（退役リスト）に入れます。

```rust
// crates/omvm-sansio-model/src/network.rs
    pub fn set(
        &mut self,
        vm: &str,
        nets: &[String],
        applied: &BTreeMap<String, u64>,
    ) -> Result<()> {
        self.check_join(vm, nets)?;
        let members = &self.members;
        self.retired.retain(|r| {
            members
                .iter()
                .filter(|m| m.net == r.net)
                .any(|m| applied.get(&m.vm).is_some_and(|&g| g < r.generation))
        });
        let generation = self.generation + 1;
        let leaving = self
            .members
            .extract_if(.., |m| m.vm == vm && !nets.contains(&m.net));
        self.retired.extend(leaving.map(|m| Retired {
            net: m.net,
            ip: m.ip,
            generation,
        }));
```

ホスト側は、各 VM が最後に `/etc/hosts` に反映した世代番号を `<VM>/hosts-generation` に記録しています（`applied.get(&m.vm)`）。`self.retired.retain(...)` の条件により、「同じネットワークに所属するすべての稼働中 VM が、そのアドレスが退役した世代 `r.generation` 以上の `/etc/hosts` を受け取ったこと」が確認されるまで、退役した IP アドレスは再利用されません（停止中の VM は次回起動時に必ず最新世代の `/etc/hosts` で始まるため待つ必要がありません）。

## 6.4 ワーカー内蔵の L2 フレームスイッチ（`src/vmm/lan.rs`）

プライベートネットワークのフレーム転送は、各 VM のワーカープロセス内で動く `omvm-lan` スレッドが直接行います。

```mermaid
graph LR
    subgraph VM_A["VM A (db)"]
        GuestA["eth1 (02:00:ac:10:00:01)"] <-->|virtio-net| KrunA["libkrun"]
        KrunA <-->|datagram_pair| LanA["omvm-lan スレッド<br/>(<db>/net.sock)"]
    end

    subgraph VM_B["VM B (web)"]
        LanB["omvm-lan スレッド<br/>(<web>/net.sock)"] <-->|datagram_pair| KrunB["libkrun"]
        KrunB <-->|virtio-net| GuestB["eth1 (02:00:ac:10:00:02)"]
    end

    LanA <-->|Unix データグラム送受信| LanB
```

`src/vmm/lan.rs` の `start` 関数と `Router` の実装を見てみましょう。

```rust
// src/vmm/lan.rs
pub fn start(ctx: &mut Context, vm: &Vm) -> Result<Variables> {
    let networks = network::load(vm.state())?;
    let mut ports = vec![];
    let mut ifaces = String::new();
    for m in networks.of(vm.name()) {
        let mac = network::mac(m.ip);
        let (ours, guest) = sys::datagram_pair()?;
        ours.set_nonblocking(true)?;
        ctx.add_net(guest.into(), mac)?;
        let prefix = networks.subnets[&m.net].prefix;
        let _ = writeln!(ifaces, "{} {}/{prefix}", network::mac_text(mac), m.ip);
        ports.push(Port {
            socket: ours,
            net: m.net.clone(),
            mac,
        });
    }
    if !ports.is_empty() {
        let socket = UnixDatagram::bind(vm.network_socket())?;
        sys::set_datagram_buffers(&socket)?;
        socket.set_nonblocking(true)?;
        let mut router = Router {
            state: vm.state().to_owned(),
            name: vm.name().to_owned(),
            socket,
            ports,
            peers: HashMap::new(),
            reloaded: Instant::now(),
        };
        router.reload();
        for peer in router.peers.values() {
            // Lost if the peer is not taking frames yet; then it reads the peers itself.
            let _ = router.socket.send_to(&[], &peer.socket);
        }
        std::thread::Builder::new()
            .name("omvm-lan".into())
            .spawn(move || {
                if let Err(e) = router.run() {
                    eprintln!("private network: {e}");
                }
            })?;
    }
    Ok(variables(
        networks.generation,
        ifaces,
        networks.hosts(vm.name()),
    ))
}
```

1. 所属するネットワークごとに `sys::datagram_pair()` で接続済みソケットペアを作り、片方（`guest`）を `ctx.add_net` で `libkrun` に渡し、もう片方（`ours`）をワーカーの `Port` リストに入れます。
2. 他の VM のワーカーからフレームを受け取るためのソケットとして `<VM>/net.sock` を `bind` します。
3. 最初に `router.reload()` で現在稼働中のピア（同じネットワークに所属し `vm.running()` が真である他 VM）を調べ、各ピアの `net.sock` に向けて「長さ 0 の空データグラム（`&[]`）」を送信します。これが「新しい VM が起動したのでピア一覧を再読み込みしてください」というウェイクアップ通知になります。

`omvm-sansio-netstack` の `lan::destination` と `lan::source` がフレームを検査し、`src/vmm/lan.rs` が転送します。

```rust
// src/vmm/lan.rs
    fn forward_guest_frame(&mut self, port: usize, frame: &[u8]) {
        let Some(destination) = lan::destination(frame, self.ports[port].mac) else {
            return;
        };
        let broadcast = destination[0] & 1 == 1;
        if broadcast || self.peers.get(&destination).is_none_or(|p| p.port != port) {
            self.refresh();
        }
        // Busy or stopped peers lose the frame. Forget only stopped peers.
        let send_and_forget = |peer: &Peer| {
            peer.port == port
                && self.socket.send_to(frame, &peer.socket).is_err_and(|e| {
                    !busy(&e)
                        && !Vm::load(&self.state, &peer.vm)
                            .is_ok_and(|vm| vm.running().unwrap_or(true))
                })
        };
        if broadcast {
            self.peers.retain(|_, peer| !send_and_forget(peer));
        } else if self.peers.get(&destination).is_some_and(send_and_forget) {
            self.peers.remove(&destination);
        }
    }

    /// Passes a frame to the guest if it comes from the worker of the peer with its source
    /// address.
    fn forward_peer_frame(&mut self, frame: &[u8], from: &SocketAddr) {
        let Some(source) = lan::source(frame) else {
            return;
        };
        let sender = |peers: &HashMap<Mac, Peer>| {
            peers
                .get(&source)
                .filter(|p| from.as_pathname() == Some(p.socket.as_path()))
                .map(|p| p.port)
        };
        let port = sender(&self.peers).or_else(|| {
            self.refresh();
            sender(&self.peers)
        });
        if let Some(port) = port {
            // A guest that is not reading loses the frame.
            let _ = self.ports[port].socket.send(frame);
        }
    }
```

イーサネットヘッダの先頭14バイトは、0〜5バイト目が「宛先 MAC アドレス」、6〜11バイト目が「送信元 MAC アドレス」、12〜13バイト目が「EtherType」です。

- 送信時のスプーフィング防止（`forward_guest_frame`）：
  自分のゲストから出てきたフレームの送信元 MAC アドレス（`frame[6..12]`）が、その NIC に割り当てた MAC アドレス（`self.ports[port].mac`）と一致しない場合は即座に破棄します。別の MAC アドレスや IPv4 アドレスを名乗る ARP パケット（`claims_other_address`）も破棄します。また、宛先 MAC の第1オクテットの最下位ビット（`destination[0] & 1`）が 1 であればブロードキャスト／マルチキャスト（ARP リクエストなど）と判定して同じネットワーク（`p.port == port`）の全ピアに送信し、0 であればユニキャストとして該当 MAC を持つピア1台だけに送信します。もし自身が複数のネットワーク（`eth1` と `eth2`）に所属していても、`p.port == port` でフィルタするため、ネットワーク間で勝手にフレームがルーティング（ブリッジ）されることはありません。
- 受信時のなりすまし防止（`forward_peer_frame`）：
  他のワーカーから `<VM>/net.sock` にフレームが届いたとき、`recv_from` が返す送信元 Unix ソケットのパス（`from.as_pathname()`）と、フレーム内の送信元 MAC アドレス（`frame[6..12]`）に対応するピアの本来のソケットパス（`p.socket.as_path()`）を照合します。両者が一致したときだけゲストの NIC にフレームを渡します。
- 自律的なピア再発見（`refresh`）：
  起動時の空データグラム通知が万一取りこぼされた場合でも、(1) ゲストがブロードキャスト（ARP など）を送ったとき、(2) 未知の宛先 MAC に送ろうとしたとき、(3) 未知のピアからフレームが届いたときに、前回の再読み込みから 1 秒以上経過していれば自動的に `reload` を実行して `networks.conf` と各 VM の `running()` 状態を読み直します。また、送信時に `WouldBlock` / `ENOBUFS`（一時的なバッファ満杯）以外のエラーが返り、かつ相手 VM が停止していた場合は、テーブルから自動的に削除します。

このように、中央に管理デーモンや仮想スイッチプロセスを一切置かず、各ワーカーの `omvm-lan` スレッドが `networks.conf` と `lease` ロックを参照し合うだけで、完全な分散型 L2 スイッチとして機能しています。

## 6.5 稼働中ゲストの `/etc/hosts` 同期（`src/network/sync.rs`, `guest/omvm-hosts`）

VM の作成・削除・ネットワーク変更が行われたとき、停止中の VM は次回の起動時に `/omvm-init` が新しい `NET_HOSTS` を `/etc/hosts` に書き込みますが、すでに起動中の関連 VM には即座に新しい名前を届ける必要があります。

これを担当するのが `src/network/sync.rs` と `guest/omvm-hosts` です。変更は次の順に進みます。

1. `network::change` がネットワークロックを取って `networks.conf` を更新し、次の世代として保存します。`network create` と `network delete` はここで終わります。
2. `create`、`update`、`delete` は VM のライフサイクルロックも取り、`network::set` を呼びます。`network::set` は稼働中のゲストが適用済みの世代を集め、再利用できるアドレスを決めます。
3. ロックを解放してから、`Change::sync` が稼働中のゲストを更新します。ロックを持たないので、起動途中の VM を待てます。
4. 各ゲストに届いた世代を `sync::update` が記録します。起動した直後の VM については `sync::record_boot` が記録します。

所属を変えられるのは停止中の VM だけなので、起動中に NIC は変わりません。

```sh
#!/bin/sh
# guest/omvm-hosts
set -eu
stage=$STAGE
read -r generation
exec 9>"$stage/hosts.lock"
flock 9
applied=$(cat "$stage/hosts-generation" 2>/dev/null) || applied=-1
[ "$generation" -gt "$applied" ] || exit 0
hosts=$(grep . || true)
tmp=$(mktemp /etc/.hosts.XXXXXX)
trap 'rm -f "$tmp"' EXIT
if [ -e /etc/hosts ]; then
    awk '/^# BEGIN omvm networks/ { skip = 1 } !skip { print } /^# END omvm networks/ { skip = 0 }' \
        /etc/hosts >"$tmp"
    chown --reference=/etc/hosts "$tmp"
    chmod --reference=/etc/hosts "$tmp"
else
    chmod 644 "$tmp"
fi
if [ -n "$hosts" ]; then
    printf '# BEGIN omvm networks\n%s\n# END omvm networks\n' "$hosts" >>"$tmp"
fi
if ! cmp -s "$tmp" /etc/hosts; then
    mv "$tmp" /etc/hosts
fi
echo "$generation" >"$stage/hosts-generation"
```

ホストの `Change::sync` は、変更の影響を受ける稼働中の VM（最大3台ずつ並列）に対し、SSH 経由で `sudo -n sh -c '<guest/omvm-hosts>'` を起動し、標準入力の1行目に `generation`、2行目以降に `/etc/hosts` のエントリを渡します。

ゲスト側の `omvm-hosts` は `/run/omvm/hosts.lock` で排他制御した上で、`/run/omvm/hosts-generation` に記録されている適用済み世代 `$applied` と比較し、`[ "$generation" -gt "$applied" ] || exit 0` によって「より新しい世代がすでに適用されていれば何もしない」ことを保証しています。これにより、複数の CLI プロセスが並行してネットワークを変更し、SSH の到着順序が前後した場合でも、古い世代の `/etc/hosts` で上書きされる（先祖返りする）ことはありません。
