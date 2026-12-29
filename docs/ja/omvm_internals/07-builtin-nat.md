# 第7章 組み込み IPv4 NAT スタックの実装 — `crates/omvm-nat`

[English](../../omvm_internals/07-builtin-nat.md) | 日本語

前章では、ワーカーの子プロセスとして起動される `omvm __nat` のライフサイクルを見ました。本章では、その中身である `crates/omvm-nat` クレートを詳しく紐解きます。

`omvm-nat` はソケットとイベントループを管理します。外部依存のない `omvm-sansio-netstack` は、I/O を行わずにパケットとプロトコルの状態を処理します。計測値は [performance.md](../performance.md) にあります。

両クレートで、ARP、IPv4 フラグメント再構築、TCP ステートマシンと輻輳制御、UDP NAT、ICMP Echo / エラー伝搬、そして DNS キャッシュリゾルバがどのように実装されているのかを見ていきましょう。

## 7.1 周辺知識：ソケットベース NAT と TCP/IP プロトコルの勘所

ユーザー空間で NAT を実装するとき、その境界条件を理解しておくとコードの見通しが格段によくなります。

```mermaid
graph LR
    subgraph Guest["ゲスト OS (10.0.2.15)"]
        GApp["アプリ (curl / apt / ssh 等)"]
        GStack["ゲスト Linux TCP/IP スタック"]
    end

    subgraph NatProc["omvm __nat (crates/omvm-nat)"]
        Wire["wire: Ethernet / ARP / IPv4 / フラグメント"]
        Tcp["tcp: TCP 状態機械・ウィンドウ・再送・輻輳制御"]
        Udp["udp: UDP マッピング・フィルタ"]
        Icmp["icmp: Echo & IP_RECVERR エラー変換"]
        Dns["dns: hosts / TTL キャッシュ / mDNSResponder"]
    end

    subgraph Host["ホスト OS カーネル"]
        HSock["非特権ソケット群<br/>(TcpStream / UdpSocket / Ping)"]
    end

    GApp <--> GStack
    GStack <-->|"L2 フレーム<br/>(UnixDatagram)"| Wire
    Wire <--> Tcp
    Wire <--> Udp
    Wire <--> Icmp
    Tcp <--> Dns
    Udp <--> Dns
    Tcp <-->|バイトストリーム| HSock
    Udp <-->|データグラム| HSock
    Icmp <-->|ICMP Echo / ERRQUEUE| HSock
```

1. ゲスト側に対しては「L2/L3/L4 のパケット処理（ゲートウェイ `10.0.2.2`）」として振る舞い、ホスト側に対しては「通常のソケット API を呼ぶアプリケーション」として振る舞います。
   なぜなら、ホスト側で生の IP パケット（Raw Socket）を送受信するには `root` 権限が必要ですが、`TcpStream` や `UdpSocket` なら一般ユーザー権限で作れるからです。
2. `omvm-sansio-netstack` がゲストの TCP コネクションを終端し、ハンドシェイク、シーケンス番号、ACK、フロー制御、再送を管理します。`omvm-nat` がこの TCP 実装とホストの `TcpStream` の間でバイト列を受け渡します。
3. 1の補数和チェックサム（Internet Checksum）：
   IPv4、TCP、UDP、ICMP のヘッダやペイロードには、16ビットワード単位で1の補数和（桁上がりを最下位ビットに足し戻す加算）を取り、最後にビット反転させたチェックサムが含まれます。この計算は全パケットに対して走るため、高速化が重要です。

## 7.2 パケットのエンコード・デコードと高速チェックサム（`wire.rs`）

`crates/omvm-sansio-netstack/src/wire.rs` は、イーサネットフレーム、ARP、IPv4 ヘッダ、フラグメント分割・再構築（`wire/fragment.rs`）、そして TCP/UDP/ICMP パケットのパースと構築を担います。

特に注目したいのが、`wire.rs` の `checksum` と `add_words` 関数です。

```rust
// crates/omvm-sansio-netstack/src/wire.rs
pub fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0;
    add_words(&mut sum, data);
    !fold(sum)
}

fn add_words(sum: &mut u32, data: &[u8]) {
    let (words, tail) = data.as_chunks::<4>();
    // Defer byte swapping until after summing; IPv4 packets fit in the wide accumulator.
    let wide: u64 = words
        .iter()
        .map(|&word| u64::from(u32::from_ne_bytes(word)))
        .sum();
    let partial = u32::from(wide as u16) + u32::from((wide >> 16) as u16) + (wide >> 32) as u32;
    *sum += u32::from(fold(partial).to_be());
    let (pairs, remainder) = tail.as_chunks::<2>();
    for &pair in pairs {
        *sum += u32::from(u16::from_be_bytes(pair));
    }
    if let Some(&last) = remainder.first() {
        *sum += u32::from(last) << 8;
    }
}

fn fold(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}
```

1の補数和には「結合則・交換則が成り立ち、さらにバイトオーダー（エンディアン）を反転させたまま足し合わせて最後に1回だけバイトスワップ（`to_be()`）しても結果が同じになる」という数学的性質があります。

素朴な実装では 2 バイトごとに `u16::from_be_bytes` でビッグエンディアンに変換しながら足しますが、`add_words` は `data.as_chunks::<4>()` で 4 バイト（`u32`）ずつネイティブエンディアン（`from_ne_bytes`）のまま `u64` アキュムレータ `wide` に一気に加算し、ループが終わった後に16ビット単位に折りたたんで（`fold`）最後に1回だけ `to_be()` を呼んでいます。これにより、64 KiB のジャンボフレームに対してもコンパイラの自動ベクトル化（SIMD 命令）が効き、極めて高速にチェックサムを計算できます。

また、`wire/arp.rs` では「ゲストがゲートウェイ（`10.0.2.2`）だけでなく、同じサブネット内の任意の IP アドレス（たとえば `10.0.2.1` など）に対して ARP リクエストを投げた場合でも、ゲスト自身の IP でなければすべて仮想ゲートウェイの MAC アドレス（`02:00:00:00:00:02`）で応答する（Proxy ARP）」ように実装されています。これにより、もしホストの物理 LAN が偶然同じサブネットを使っていても、ゲストからそのホストへの通信がゲートウェイ経由で正しくルーティングされます。

## 7.3 イベントループと出力の最適化（`poll.rs`, `output.rs`）

`omvm __nat` はスレッドを増やさず、`crates/omvm-nat/src/poll.rs` の単一イベントループ（`Nat::run`）ですべての通信を多重化処理しています。

```rust
// crates/omvm-nat/src/poll.rs
            let now = Instant::now();
            // Consume host readiness before reading guest frames, which can create or replace flows.
            self.host_events(&events, &fds[2..], &mut packet, now);
            self.out.flush_ack();
            if fds[1].revents & libc::POLLIN != 0 {
                self.receive_frames(&mut packet, now)?;
            }
```

### 1. バックプレッシャー制御と macOS の指数バックオフ

ゲストが受信処理で忙しく、ゲスト側の `virtio-net` ソケットの受信バッファが満杯になったとき、`Output`（`output.rs`）は送信できなかったフレームを最大 `FRAME_BACKLOG`（32フレーム）まで `pending` キューに保持してフレームの順序を守ります。

そして `self.out.backlogged()`（未送信フレームがある状態）の間は、`host_interests` においてホスト側の TCP/UDP ソケットの `POLLIN` 監視を一時的に外します。データをホストソケットから読まずにカーネルバッファに留めておくことで、メモリを余計に消費せず自然にホスト側へバックプレッシャー（背圧）がかかります。

また、Linux では Unix データグラムソケットの相手側キューが空くと `POLLOUT` で通知されますが、macOS のカーネルはデータグラムソケットの `POLLOUT` に相手側キューの状態を反映しません（常に書き込み可能と返した上で `send` が `ENOBUFS` で失敗します）。そこで macOS では `MACOS_FRAME_RETRY`（50マイクロ秒）から最大 10 ミリ秒まで倍々に増える指数バックオフタイマーで再送を試みる実装になっています。

### 2. 遅延 ACK の統合（ACK Coalescing：`Output::batch_ack`）

ゲストからホストへ向けて大量のデータをアップロードするとき、ゲストは連続して多数のデータセグメントを送ってきます（`receive_frames` は1回の `poll` で最大 `BATCH = 32` フレームをまとめて処理します）。もし1フレーム受け取るたびに即座に空の ACK フレームをゲストへ送り返すと、データグラムソケットの往復回数が倍増してしまいます。

そこで `Output::batch_ack`（`output.rs`）は、ペイロードを持たない純粋な進行 ACK（`reply.flags == ACK && reply.payload.is_empty()`）を `self.deferred` に1つだけ保留します。

```rust
// crates/omvm-nat/src/output.rs
    pub(super) fn batch_ack(&mut self, flow: Flow, reply: Reply<'_>, data: bool) {
        if data && reply.flags == ACK && reply.payload.is_empty() {
            // Only collapse strictly advancing ACKs; duplicate ACKs carry loss information.
            if !self.deferred.as_ref().is_some_and(|(prev_flow, prev)| {
                *prev_flow == flow && prev.seq == reply.seq && tcp::seq_after(reply.ack, prev.ack)
            }) {
                self.flush_ack();
            }
            self.deferred = Some((
                flow,
                Reply {
                    payload: &[],
                    ..reply
                },
            ));
        } else {
            self.flush_ack();
            self.tcp(flow, reply);
        }
    }
```

同じフローでさらに進んだ ACK（`tcp::seq_after(reply.ack, prev.ack)`）が発生すれば古い ACK を上書きして1つにまとめ、1500バイト以上受信した時点や次の `poll` の直前、あるいは逆方向のデータ返信（ピギーバック ACK）が発生した時点でまとめて送信します。ただし、パケットロスを伝える「重複 ACK（Duplicate ACK）」は同じ `ack` 番号を持つため上記の条件が偽になり、統合されずに1つずつ正確に送信されます。

## 7.4 ユーザー空間 TCP の実装（`tcp.rs`, `tcp/*`）

`crates/omvm-sansio-netstack/src/tcp.rs` とそのサブモジュールが TCP の状態遷移、NewReno 輻輳制御、再送タイマーを管理します。`omvm-nat` は初期シーケンス番号を生成し、セグメント、ホストから受け取ったバイト列、現在時刻を渡します。

`omvm-nat` の `Tcp::drive` は、接続開始、ゲストのセグメント受信、タイマー満了を含むホストの `poll` 結果を 1 件ずつ処理します。次のイベントに進む前やフローを削除する前に、`poll_transmit()` が `None` を返すまで送信セグメントを取り出すため、切断時の最後の ACK や RST も送信できます。TCP 側はヘッダーを送信順に保持し、ペイロードは再送キューから借用するので、送信用に複製する必要はありません。

### 1. コネクション確立の流れ（アウトバウンドとインバウンド）

- ゲストからの外向き接続（`Tcp::outbound`）：
  ゲストが `SYN` を送ってきたとき、`omvm-nat` は即座に `SYN+ACK` を返すのではなく、まずホスト側で非ブロッキングの `TcpStream` を作成して宛先へ `connect` を開始し、フェーズを `Phase::AwaitHost` にします。そしてホストのソケットが接続完了（`POLLOUT`）になって初めてゲストへ `SYN+ACK` を返します（`Phase::AckWait`）。
  もしホスト側の `connect` が `ECONNREFUSED`（接続拒否）で失敗すればゲストへ `RST` を返し、`ENETUNREACH` や `EHOSTUNREACH` であれば対応する ICMP Destination Unreachable を返します。こうすることで、「ゲスト内では接続成功したように見えたのに直後に切れる」という不自然な挙動を防ぎ、本物のルーター越しの接続と同じセマンティクスを保っています。
  また、RFC 5382 REQ-1 に従い、同じゲストポートから複数の異なる外部宛先へ接続する場合は `SO_REUSEADDR` / `SO_REUSEPORT` を用いて同じホスト側ローカルポートを共有します（`tcp_port` 関数）。
- ホストからのポート転送接続（`Tcp::inbound`）：
  `-p HOST:GUEST` のリスナーが接続を `accept` した場合は、ゲートウェイ IP（`10.0.2.2`）のエフェメラルポートからゲストへ向けて `SYN` を送り（`Phase::SynSent`）、ゲストから `SYN+ACK` が返ってきたら `ACK` を返して `Phase::Established` に遷移します。

### 2. ウィンドウ管理、SWS 回避、アウトオブオーダー受信（`tcp/receive.rs`）

65520 バイトのジャンボ MTU を活かすため、`omvm-nat` はゲストに対して最大 1 MiB（`MAX_RECV_BUFFER`、ウィンドウスケールシフト `WINDOW_SCALE = 4`）の受信ウィンドウを提供します。

```rust
// crates/omvm-sansio-netstack/src/tcp/receive.rs
    /// Receiver SWS avoidance (RFC 9293 section 3.8.6.2.2): open the window only by at
    /// least a segment or half the buffer, and never move its right edge left.
    pub(super) fn window_to_offer(&self) -> usize {
        let offered = self.receive_window();
        let room = self.rx_room();
        if room >= offered + (self.rx_capacity() / 2).min(receive_mss(self.mtu)) {
            room
        } else {
            offered
        }
    }
```

ホスト側のソケットが少しずつデータを読んでバッファに数バイトの空きができたからといって、すぐに小さなウィンドウ更新を広告してしまうと、ゲストが細切れの小さなセグメントばかりを送るようになる「Silly Window Syndrome（SWS：愚かなウィンドウ症候群）」が発生します。`window_to_offer` は RFC 9293 に従い、「空き容量が 1 MSS（約 64 KiB）またはバッファの半分以上増えるまでウィンドウの右端を広げない」ことで SWS を防いでいます。

また、シーケンス番号が飛んだセグメント（アウトオブオーダー）が届いた場合は、`buffer_ahead` によってギャップの後ろの連続領域1つ分を `self.ahead` に保持しておき、欠けていたセグメントが届いた瞬間にまとめて `self.rx` に合流させることで、無駄な再送を減らしています。

### 3. RTO 計算と NewReno 輻輳制御（`tcp/recovery.rs`）

ホストからゲストへ送ったデータセグメントは、ゲストから ACK が返るまで `flights: VecDeque<Flight>` に保持されます。

- `Rto`：再送されていないセグメント（Karn のアルゴリズム）の送信時刻 `sent_at` から ACK 到着までの往復時間（RTT）を計測し、平滑化 RTT（`srtt`）と分散（`rttvar`）から再送タイムアウト時間（最小 200 ms〜最大 60 s）を動的に更新します。また相手ウィンドウが 0 になった場合は Persist タイマーでウィンドウプローブを送信します。
- `Congestion`：スロースタートと輻輳回避に加え、3回の重複 ACK による高速再送（Fast Retransmit）と RFC 6582 NewReno の Partial ACK 処理（リカバリ中に一部のセグメントだけが ACK された場合、次の未確認セグメントを即座に再送する）を実装しています。

## 7.5 UDP、非特権 ICMP Echo、Linux エラーキューの伝搬（`udp.rs`, `icmp.rs`）

### 1. UDP マッピングとフィルタリング（`udp.rs`）

ゲストがある UDP ポート（たとえば `50000`）から外部へパケットを送ると、ゲストポートごとに1つのホスト `UdpSocket`（`Udp` 構造体）が作られます。

- Endpoint-Independent Mapping（RFC 4787 REQ-1）：ゲストの同じポートから異なる外部サーバー A, B に送った場合、同じホストソケットから送信されるため、外部から見える送信元ポート番号が同一に保たれます（STUN などの NAT 越えプロトコルが動作する条件）。
- Address and Port-Dependent Filtering（RFC 4787 REQ-8）：そのゲストポートが過去にパケットを送ったことがある外部エンドポイント（`peers: HashMap<SocketAddrV4, Instant>`、有効期限 5 分）からの返信データグラムだけをゲストに通し、無関係な外部ホストからのパケットは破棄します。また、テーブルが上限（`MAX_FLOWS = 1024`）に達したときは、最も古くから通信がないエントリ（`expires` が最小のもの）を自動的に追い出して新しい通信を通します。
- TTL と DF ビットの引き継ぎ（`sys::set_path`）：ゲストの IPv4 ヘッダの `TTL - 1` と `DF`（Don't Fragment）ビットを `setsockopt(IP_TTL)` および `IP_MTU_DISCOVER`（Linux）/ `IP_DONTFRAG`（macOS）でホストソケットに設定してから送信します。これにより、ゲスト内で `traceroute` や Path MTU Discovery を実行した際に正確な結果が得られます。

### 2. 非特権 ICMP Echo ソケットと OS 差分の吸収（`icmp/ping.rs`）

ゲストから `ping 8.8.8.8` を実行したとき、生の ICMP ソケット（`SOCK_RAW`）には `root` 権限が必要です。しかし Linux と macOS の両方に、`socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP)` で作成できる「非特権 Ping ソケット」が存在します。

```rust
// crates/omvm-nat/src/icmp/ping.rs
        // macOS includes the IPv4 header and can deliver other ICMP messages.
        let start = if cfg!(target_os = "macos") {
            usize::from(buf[0] & 0x0f) * 4
        } else {
            0
        };
        let Some(message) = buf.get_mut(start..n) else {
            return Ok(None);
        };
        if message.len() < 8
            || message[0] != 0
            || message[1] != 0
            || (cfg!(target_os = "macos") && message[4..6] != guest_id.to_be_bytes())
        {
            return Ok(None);
        };
        message[4..6].copy_from_slice(&guest_id.to_be_bytes());
        message[2..4].fill(0);
        let checksum = crate::wire::checksum(message);
        message[2..4].copy_from_slice(&checksum.to_be_bytes());
```

ここでも Linux と macOS のカーネルの挙動の違いが丁寧に吸収されています。

- Linux の非特権 ping ソケットは、送信時にカーネルが ICMP Identifier をソケットのローカルポート番号に書き換え、そのソケット宛ての Echo Reply だけを（IPv4 ヘッダを除いた ICMP メッセージ先頭から）返してくれます。
- 一方 macOS の非特権 ping ソケットは、受信バッファの先頭に IPv4 ヘッダが付いた状態で返り、さらに他のプロセスの Echo Reply まで届くことがあります。そのため macOS では IPv4 ヘッダ長（`usize::from(buf[0] & 0x0f) * 4`）だけ読み飛ばし、Identifier（`message[4..6]`）が `guest_id` と一致するかを検査しています。そして最後に `guest_id` を書き戻して ICMP チェックサムを再計算し、ゲストへ返します。

### 3. ホストが受信した ICMP エラーの伝搬（`icmp/host_error.rs`）

ゲストが UDP で `traceroute` を実行したとき、途中のルーターから返ってくる ICMP Time Exceeded（Type 11）や Destination Unreachable（Type 3）は、ホストのカーネルが受信します。これをどうやって非特権プロセスの `omvm-nat` が読み取り、ゲストに伝えるのでしょうか。

Linux には `setsockopt(fd, IPPROTO_IP, IP_RECVERR, 1)` という機能があります。これを有効にすると、そのソケットが送信したパケットに対する ICMP エラーがソケットの「エラーキュー（`MSG_ERRQUEUE`）」に格納されます。`icmp/host_error.rs` の `drain` 関数は、`recvmsg(fd, &mut message, MSG_ERRQUEUE | MSG_DONTWAIT)` を呼び出し、補助データ（`cmsg`）の `sock_extended_err` 構造体から「どのルーター（`SO_EE_OFFENDER`）が、どの ICMP Type/Code（`ee_type`, `ee_code`）と次世代 MTU（`ee_info`）を返したか」を取り出します。そして引用された元パケットの送信元ポート番号をゲストのポート番号に書き戻した上で、完全な ICMP エラーパケットを組み立ててゲストへ届けます。

また、macOS では非特権ソケットから ICMP エラーキューを読めませんが、DF ビット付きの大きなパケットを送ろうとしてホストソケットが `EMSGSIZE` を返した際には、`sys::interface_mtu`（`getifaddrs` システムコールで出力インターフェースの `ifi_mtu` を調べる）を使って、ゲートウェイから ICMP Fragmentation Needed（Type 3, Code 4）に実際の MTU 値を添えてゲストに返すことで、Path MTU Discovery が機能するようにしています。

## 7.6 ゲートウェイ DNS リゾルバの実装（`dns.rs`, `dns/*`）

ゲストの `/etc/resolv.conf` はゲートウェイ `10.0.2.2` を指しています。`crates/omvm-nat/src/dns/` は、UDP と TCP の 53 番ポートでゲストからの DNS クエリを受け付け、以下の3段階で高速かつ正確に解決します。

1. ローカルの名前（`dns/hosts.rs`）：
   `host.omvm.internal` はゲートウェイのアドレスに解決します。ホストの `/etc/hosts` に書かれている開発用のホスト名（A / AAAA レコード）があれば、外部に問い合わせることなくその場で応答を組み立てて返します（ファイル更新時刻 `mtime` と inode を監視し、変更されたときだけ再パースします）。
2. TTL 連動キャッシュ（`crates/omvm-sansio-netstack/src/dns/cache.rs`、UDP クエリ用）：
   一度解決した応答は、レコードの最小 TTL の範囲内でメモリ上にキャッシュします。次回同じ質問が来た際は、クエリ ID を書き換えて残りの経過時間（秒）を各レコードの TTL から減算し、わずか約 33 マイクロ秒で即座に応答します。CNAME チェーンの先にレコードが存在しないネガティブ応答（NODATA / NXDOMAIN）も SOA の最小 TTL に従って正しくキャッシュします。
3. アップストリームへのフォワードと macOS `mDNSResponder` 連携（`dns/system.rs`）：
   Linux ではホストの `/etc/resolv.conf` から最大8個のネームサーバーを読んでフォワードします。
   一方、macOS では `/etc/resolv.conf` だけを見ても不十分です。なぜなら、macOS で企業 VPN（Tailscale や各種コーポレート VPN）に繋いでいる場合、特定のドメイン（たとえば `*.internal.example.com`）だけ別の DNS サーバーに向ける設定（Split DNS / `/etc/resolver/`）は macOS のシステムデーモン `mDNSResponder` が管理しており、`/etc/resolv.conf` には現れないからです。
   そこで `dns/system.rs` は、macOS 標準の `libSystem` に含まれる C API `DNSServiceQueryRecord`（`<dns_sd.h>`）を呼び出す内蔵 DNS アダプタを実装しています。これにより、ゲスト内のプログラムからの DNS 問い合わせも、ホストの macOS アプリケーションとまったく同じ VPN・ドメイン別ルーティングルールに従って解決されます。
