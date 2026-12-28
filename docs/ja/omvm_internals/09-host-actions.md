# 第9章 ホストアクションの仕組みとプロセス制御 — `src/action/`, `guest/omvm-action`

[English](../../omvm_internals/09-host-actions.md) | 日本語

仮想マシンの中で作業するユーザーや AI エージェントにとって、「ホストのブラウザで GitHub のページやプレビュー画面を開きたい」「ホストにだけ認証情報がある `gh` コマンドで main ブランチ向けの PR を作成したい」「ゲストの中から自分自身の VM を停止（`poweroff`）したい」といった場面があります。

しかし、ゲストの中にホストへの SSH 秘密鍵や無制限の `gh` トークンを渡してしまうと、VM で隔離した意味がなくなってしまいます。そこで `omvm` が提供するのが「ホストアクション（`--actions`）」です。ホスト側の `~/.config/omvm/actions/<名前>` に置いた実行可能スクリプトだけを、ゲストから同名のコマンドとして呼び出すことができます。

本章では、`src/action/`（`mod.rs`、`protocol.rs`、`monitor.rs`、`control.rs`）とゲスト側のクライアント `guest/omvm-action` が連携して実現する RPC（遠隔手続き呼び出し）プロトコルと、厳密なプロセスグループ制御の実装を解説します。

## 9.1 周辺知識：プロセスグループ、`waitid(WNOWAIT)`、`close_range(2)`

ホストアクションの実装には、Unix プロセス管理の精髄とも言える3つのシステムプログラミング技術が使われています。

### 1. プロセスグループ（Process Group）と `kill(-pgid)`

ホストアクションとして実行されたシェルスクリプトが、内部で子プロセスや孫プロセス（たとえば `git` や `curl`、あるいはバックグラウンドのサブシェル）を起動したとします。このとき、ゲスト側でユーザーが `Ctrl-C` を押してアクションをキャンセルしたり、タイムアウト（`--action-timeout`）に達したり、あるいはメインスクリプトが終了したりした際、メインスクリプトだけでなく「そのスクリプトが生み出した子孫プロセス群」もまとめて終了させる必要があります。

Unix では、すべてのプロセスは「プロセスグループ ID（PGID）」を持っています。アクションのメインスクリプトを起動するときに `command.process_group(0)`（システムコールでは `setpgid(0, 0)`）を指定すると、そのメインスクリプトの PID と同じ番号を持つ新しいプロセスグループが作られ、そこから fork された子孫プロセスも既定で同じ PGID を引き継ぎます。

そして `kill(2)` システムコールの第1引数に「負の PGID（`-pid`）」を渡すと、カーネルはそのプロセスグループに所属するすべてのプロセスに対して一斉にシグナルを送ります。

### 2. `waitid(2)` の `WNOWAIT` オプションによる PID 再利用防止

ここで第5章でも登場した「PID 再利用問題」が再び顔を出します。

メインスクリプト（PID = PGID = `5000`）が終了したあと、残った子孫プロセスを掃除するために `kill(-5000, SIGKILL)` を送りたいとします。もし通常の `child.wait()`（`waitpid`）で先にメインスクリプトの終了ステータスを回収（reap）してしまうと、その瞬間にカーネル内で PID `5000` が空き番号になり、別の無関係なプロセス（または別の新しいプロセスグループ）に `5000` が割り当てられる可能性があります。その状態で `kill(-5000, SIGKILL)` を呼ぶと惨事になります。

これを解決するのが POSIX の `waitid(P_PID, pid, &info, WEXITED | WNOWAIT)` です。

- `WEXITED`：子プロセスが終了するまでブロックして待ちます。
- `WNOWAIT`：「子プロセスが終了したという事実だけを確認し、子プロセスをゾンビ状態（unreaped）のまま残す」というフラグです。

子プロセスがゾンビとして残っている限り、OS カーネルは絶対にその PID（`5000`）を他のプロセスに再利用しません。したがって、以下の手順を踏めば 100% 安全にプロセスグループを終了させることができます。

1. `waitid(..., WEXITED | WNOWAIT)` でメインスクリプトの終了を検知する（PID `5000` はゾンビとして予約されたまま）。
2. `kill(5000, SIGKILL)` と `kill(-5000, SIGKILL)` でプロセスグループ全体を確実に終了させる。
3. 最後に通常の `child.wait()` を呼んでゾンビを回収し、終了コードを取得する。

### 3. ファイルディスクリプタの漏洩問題と `close_range(2)`

ワーカープロセス（`omvm __worker`）の内部では、`libkrun` の C コードが VM のディスクイメージ（`overlay.img` など）や vsock のソケット、KVM のデバイスなどを多数 `open` しています。C ライブラリが開いたファイルディスクリプタには `FD_CLOEXEC`（`exec` 時に自動で閉じるフラグ）が付いていないことがあります。

もしワーカーから直接ユーザーのアクションスクリプトを起動し、そのスクリプトがバックグラウンドデーモン（たとえば `omvm forward` など）を新しいセッションで立ち上げたとすると、そのデーモンが `libkrun` のディスク FD やソケット FD を開いたまま保持し続けてしまいます。すると、後で VM を停止・削除しようとしてもディスクやソケットが解放されないという問題が起きます。

これを防ぐため、ワーカーはスクリプトを直接起動せず、一度クッションとなる補助プロセス `omvm __action_monitor` を起動します。そして `__action_monitor` はシングルスレッドの状態で、標準入出力（FD `0`, `1`, `2`）以外のすべてのファイルディスクリプタ（FD `3` 以上）を綺麗さっぱり閉じてからスクリプトを起動します。Linux 5.9 以降では `close_range(3, ~0U, 0)` というシステムコール1回でこれを高速に行えます（macOS や古い環境では `/dev/fd` または `/proc/self/fd` を走査して `close` します）。

## 9.2 ホストアクションの全体像と通信経路

ホストアクションに関わるプロセスとソケットの全体像を図に示します。

```mermaid
sequenceDiagram
    participant Guest as ゲスト (guest/omvm-action)
    participant Worker as ワーカー (src/action/mod.rs)
    participant Monitor as 補助プロセス (omvm __action_monitor)
    participant Script as ホストスクリプト (~/.config/omvm/actions/NAME)
    participant CLI as ホスト CLI (omvm action list/cancel)

    Note over Guest,Worker: 接続 1: アクション実行リクエスト (vsock:6004 → action.sock)
    Guest->>Worker: REQUEST_VERSION\0TOKEN\0NAME\0ARGC\0ARGS...\0CONTEXT...\0\0LEN\0 + stdin
    Worker->>Monitor: spawn (stdin=制御ソケット, stdout/stderr=ゲスト接続)
    Worker->>Monitor: 制御ソケット経由で stdin データを送信
    Monitor->>Script: close_inherited_fds() 後、独立プロセスグループで起動
    Script-->>Guest: stdout / stderr がそのままゲスト接続へ流れる
    CLI-->>Worker: (任意) actctl.sock 経由で list または cancel TOKEN
    Guest-->>Worker: (任意) Ctrl-C 時に別接続で CANCEL_VERSION\0TOKEN\0
    Worker-->>Monitor: (キャンセル時) 制御ソケットの書き込み側を shutdown
    Monitor->>Script: 終了待機 (WNOWAIT) → SIGTERM/SIGKILL でグループ掃除 → wait()
    Monitor-->>Worker: 終了コード (0..255, キャンセルは 130, タイムアウトは 124)
    Worker-->>Guest: 接続 1 を閉じる (EOF)

    Note over Guest,Worker: 接続 2: 終了ステータスの問い合わせ
    Guest->>Worker: STATUS_VERSION\0TOKEN\0
    Worker-->>Guest: "<終了コード>\n" を返して閉じる
```

ここには2種類のソケットが登場します。

- `<VM>/action.sock`（vsock ポート 6004 にマップ）：ゲストの `omvm-action` クライアントが接続するソケットです。最大同時実行数 `MAX_RUNNING`（4つ）に制限されています。
- `<VM>/actctl.sock`（ホスト専用、ゲストには非公開）：ホストの `omvm action list NAME` や `omvm action cancel NAME ID` が接続する制御用ソケットです（`src/action/control.rs`）。ゲスト用の4枠とは独立しているため、4枠すべてが埋まっている最中でもホストから一覧表示やキャンセルが確実に行えます。

## 9.3 プロトコル v4 と2接続に分ける理由（`src/action/protocol.rs`）

`src/action/protocol.rs` で定義されているプロトコル（バージョン4：`omvm-action/4`）を見てみましょう。すべてのフィールドは NUL バイト（`\0`）で区切られます。

```rust
// src/action/protocol.rs
pub const REQUEST_VERSION: &str = "omvm-action/4";
pub const STATUS_VERSION: &str = "omvm-action-status/4";
pub const CANCEL_VERSION: &str = "omvm-action-cancel/4";
/// The context the guest may set; the rest is dropped. The host sets `OMVM_VM`.
pub const CONTEXT: [&str; 8] = [
    "OMVM_PWD",
    "OMVM_UID",
    "OMVM_GID",
    "OMVM_GIT_ROOT",
    "OMVM_GIT_BRANCH",
    "OMVM_GIT_HEAD",
    "OMVM_GIT_REMOTE",
    "OMVM_GIT_REMOTE_URL",
];
/// The header and stdin together.
pub const MAX_REQUEST: usize = 1 << 20;
```

なぜ1本の接続の中で「標準出力の送信」と「終了ステータスの送信」を両方行わず、わざわざ「1本目の接続で出力を流し切って閉じ、2本目の接続（`STATUS_VERSION`）でトークン（UUID）を指定して終了ステータスを受け取る」という2接続方式にしているのでしょうか。

これには2つの深い理由があります。

1. ストリームのフレーミング不要化：
   1本目の接続は、ホスト側がリクエストヘッダを読み取ったあと、そのソケットディスクリプタ（`stream`）をそのままアクションスクリプトの `stdout` と `stderr` に渡します（`Stdio::from(OwnedFd::from(stream.try_clone()?))`）。もし同じストリームの末尾に終了コードを混ぜようとすると、スクリプトのバイナリ出力と終了コードを区別するためにチャンクエンコーディングのような複雑なフレーミングが必要になり、ワーカーがスクリプトの出力を毎回仲介しなければならなくなります。接続を分ければ、1本目の接続は「スクリプトの出力そのもの」になり、接続のクローズ（EOF）が出力の終わりを自然に表します。
2. `libkrun` の vsock リセット挙動への対処：
   ゲスト側も同様に、「送信データが終わったことを伝えるためにクライアント側から `shutdown(SHUT_WR)`（片方向クローズ）を送る」ことをしません。代わりにリクエストヘッダ内に `input_len`（標準入力のバイト数）を明記し、ホスト側はちょうどそのバイト数だけ読み取ります。また、ゲスト側クライアント（`guest/omvm-action`）は `socat` に `nofork` オプションを付けて実行します。

```sh
# guest/omvm-action
connect() {
    mode=$1
    shift
    OMVM_ACTION_IO=$mode OMVM_ACTION_MESSAGE=$message OMVM_ACTION_TOKEN=$token \
        exec "$@" socat -d0 "VSOCK-CONNECT:2:$ACTION_PORT" "EXEC:$STAGE/bin/omvm-action,nofork" 4>&1
}
```

第1章・第8章でも触れた `libkrun` の vsock 実装の癖として、「ホスト側が出力を書き込んで即座にソケットを閉じたとき、もしゲスト側がまだ出力を読み切っていない（受信クレジットが0になった）状態だと、`libkrun` が RST（リセット）を送ることがあり、Linux カーネルの vsock ドライバはその後そのソケットを二度と『書き込み可能（POLLOUT）』と報告しなくなる」という現象があります。

通常の `socat`（fork モード）は双方向の `select`/`poll` ループを回すため、この現象が起きると固まってしまいます。しかし `nofork` を指定すると、`socat` は vsock ソケットをそのまま標準入出力（FD 0 と 1）に割り当てて `omvm-action` 自身に `exec` します。そして `send` モードの `omvm-action` は「まず `cat "$OMVM_ACTION_MESSAGE"` でリクエスト全文をブロッキング書き込みし、終わったら `exec cat >&4` で EOF までブロッキング読み取りするだけ」という直線的な動きをするため、`POLLOUT` の状態異常に影響されず確実に最後まで出力を読み切ることができます。

また、プロトコルのセキュリティ面として、ゲストから送られてくる環境変数（コンテキスト）は `read_request` 内でホワイトリスト `CONTEXT`（`OMVM_PWD` や `OMVM_GIT_BRANCH` など8個）に含まれるものだけが抽出され、`PATH` や `LD_PRELOAD`、`OMVM_VM` といった変数をゲストが送りつけてもすべて無視されます（`OMVM_VM` はホストのワーカー自身が設定します）。

## 9.4 トークンの状態管理と先行キャンセル（`src/action/mod.rs`）

ワーカー内の `Requests` 構造体（`src/action/mod.rs`）は、UUID トークンをキーとしてアクションの状態を管理しています。

```rust
// src/action/mod.rs
#[derive(Default)]
struct Tokens {
    open: BTreeMap<String, Open>,
    /// Exit statuses not yet taken by clients, oldest token first.
    finished: VecDeque<(String, i32)>,
    /// Guest cancellations received before the action started, oldest token first.
    early: VecDeque<(String, Instant)>,
}

enum Open {
    /// The request's header has arrived, but its action has not started yet.
    Reserved,
    Running {
        name: String,
        /// The action monitor's control socket.
        control: UnixStream,
    },
}
```

アクションのトークンは以下の状態遷移をたどります。

1. `Open::Reserved`：リクエストヘッダを受信し、トークンの重複がないことを確認して予約した状態（まだ標準入力を読み取っている最中で、`__action_monitor` は起動していない）。
2. `Open::Running { name, control }`：`__action_monitor` を起動し、キャンセル通知用の制御ソケット `control` を保持している状態。`omvm action list` に表示されるのはこの状態のアクションです。
3. `finished` キュー：アクションが終了し、ゲストからの 2 本目の接続（`STATUS_VERSION`）で終了コードが回収されるのを待っている状態（最大 `KEPT_STATUSES = 64` 件まで保持し、回収されると削除される）。

ここで `early` というキューがある理由を考えてみましょう。

ゲスト側でユーザーがアクションを実行し、その直後に素早く `Ctrl-C` を押したとします。ゲストの `omvm-action` は `INT` トラップで別接続を開き、`CANCEL_VERSION` と `token` をホストへ送ります。もし第1接続（リクエスト本体、特に大きな標準入力を伴う場合）の処理よりも先に、第2接続（キャンセル要求）のスレッドが `requests.cancel(&token, true)` に到達したらどうなるでしょうか。

その時点ではまだ `Open::Running` になっていないため、もしキャンセル要求を単に「該当なし」として捨ててしまうと、直後にアクションが起動してキャンセルし損ねてしまいます。そこで `cancel` メソッドは、ゲストからのキャンセルが届いた時点でまだ `Running` でなければ `early` キューにトークンと現在時刻を記録しておきます。そして直後に第1接続側が `requests.start` を呼んだ瞬間に `early` キューを照合し、先行キャンセルが存在すれば即座に `control.shutdown(Shutdown::Write)` を呼んでアクションを停止させます。

また、`execute` 関数で `__action_monitor` を起動する前の以下のコメントと処理も重要です。

```rust
// src/action/mod.rs
    // All of stdin before the script starts: libkrun's vsock device blocks on a
    // full host socket, which would stall every vsock connection of the VM (SSH
    // included) while the script writes output instead of reading.
    let mut input = vec![0; request.input_len];
    reader.read_exact(&mut input)?;
```

第8章で見たのと同じ `libkrun` の vsock ストール問題を防ぐため、スクリプトを起動する前にリクエストの標準入力（最大 1 MiB）をすべてホスト側のメモリ `input` に読み切ってしまい、vsock の受信バッファを完全に空にしてからスクリプトを起動しています。

## 9.5 監視プロセス `__action_monitor` の実装（`src/action/monitor.rs`）

最後に、ワーカーからスポーンされる補助プロセス `omvm __action_monitor`（`src/action/monitor.rs`）の `run` 関数を見てみましょう。

```rust
// src/action/monitor.rs
pub fn run(input_len: usize, timeout: u32, path: &Path, args: Vec<OsString>) -> Result<i32> {
    if input_len > super::MAX_REQUEST {
        return Err(err("invalid action input length"));
    }
    close_inherited_fds()?;
    // A copy of stdin, the control socket: taking over fd 0 itself would need unsafe.
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut input = vec![0; input_len];
    match control.read_exact(&mut input) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(CANCELLED),
        Err(e) => return Err(e.into()),
    }
    if sys::poll(
        &mut [sys::pollfd(control.as_raw_fd(), libc::POLLIN)],
        Some(Duration::ZERO),
    )? {
        return Ok(CANCELLED);
    }

    reset_sigchld()?;
    unblock_sigterm()?;
    let (finished, notify) = UnixStream::pair()?;
    let mut command = Command::new(path);
    command
        .args(args)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| err(format!("{}: {e}", path.display())))?;
    let pid = child.id() as libc::pid_t;
    let deadline = (timeout != 0).then(|| Instant::now() + Duration::from_secs(timeout.into()));
    // WNOWAIT pins the group's ID until after the final signal. Reaping the leader
    // here instead would permit a reused ID to target an unrelated process group.
    let observed = thread::Builder::new().spawn(move || {
        let result = observe_exit(pid);
        drop(notify);
        result
    });
    let end = match &observed {
        Ok(_) => feed(child.stdin.take(), input)
            .and_then(|()| wait_for_end(control.as_fd(), finished.as_fd(), deadline)),
        Err(e) => Err(e.kind().into()),
    };
    if !matches!(end, Ok(End::Exited)) {
        signal_group(pid, libc::SIGTERM);
        thread::sleep(GRACE);
    }
    signal_group(pid, libc::SIGKILL);
    // Join before reaping: the observer must not see a recycled child ID.
    let observation: Result<()> = match observed {
        Ok(handle) => match handle.join() {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(err("action exit observer panicked")),
        },
        Err(e) => Err(e.into()),
    };
    let status = child.wait();
    observation?;
    let (end, status) = (end?, status?);
    Ok(match end {
        End::Exited => sys::status_code(status),
        End::Cancelled => CANCELLED,
        End::TimedOut => TIMED_OUT,
    })
}
```

この関数は、9.1節で解説したシステムプログラミングの技法が見事に組み合わさっています。

1. `close_inherited_fds()`：スレッドを1つも作る前のシングルスレッド状態で、ワーカーから引き継いだ FD 3 番以降をすべて閉じます。
2. 制御ソケットからの `input` 受信とキャンセル確認：
   ワーカーと繋がっている `control` ソケット（FD 0）から `input_len` バイトの標準入力を受け取ります。ワーカー側は `input` を書き込んだ後も、アクションが完了するかキャンセルされるまで `control` ソケットの書き込み側を開いたままにします。もしすでにキャンセルされてソケットが閉じられていれば（`POLLIN` が即座に反応すれば）、スクリプトを1ミリ秒も起動することなく `CANCELLED`（130）で終了します。
3. スクリプトの起動と終了監視スレッド（`observe_exit`）：
   `command.process_group(0)` でスクリプトを新しいプロセスグループのリーダーとして起動します。もし `input` が空（0バイト）なら、書き込みスレッドすら作らず `Stdio::null()` を渡します。そして別スレッドで `observe_exit(pid)`（`waitid(..., WEXITED | WNOWAIT)`）を走らせ、スクリプトが終了したらソケットペアの片割れ `notify` を `drop` してメインスレッドに知らせます。
4. 3つの終了条件の多重待ち（`wait_for_end`）：
   メインスレッドは `sys::poll` で `control`（ワーカーからのキャンセル通知、またはワーカー自身の `SIGKILL` によるソケット EOF）と `finished`（`notify` が閉じられたことによるスクリプト自然終了通知）の2つの FD を、タイムアウト `deadline` 付きで同時に待ち受けます。
5. プロセスグループの確実なクリーンアップ：
   - キャンセルまたはタイムアウトだった場合（`!matches!(end, Ok(End::Exited))`）は、まずグループ全体に `SIGTERM` を送り、猶予期間 `GRACE`（250ミリ秒）待ってから `SIGKILL` を送ります。
   - スクリプトが自発的に終了した場合（`End::Exited`）でも、スクリプトが同じプロセスグループ内に残したバックグラウンドプロセスを掃除するために `signal_group(pid, libc::SIGKILL)` を送ります。この時点では `WNOWAIT` のおかげでメインスクリプト自身はまだゾンビとして PID を保持しており、メインスクリプトの終了ステータスが `SIGKILL` で上書きされることもありません。
   - そして最後に `observed` スレッドを `join` してから `child.wait()` でゾンビを回収し、終了コード（またはキャンセルの `130`、タイムアウトの `124`）を返します。

この二段構えのアーキテクチャによって、ゲストからのキャンセル、ホストの `omvm action cancel` からのキャンセル、実行タイムアウト、さらには VM の強制終了（ワーカーへの `SIGKILL`）のどのケースにおいても、孤児プロセスや FD リークを残さずクリーンに後片付けが行われます。
