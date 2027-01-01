# 第8章 vsock 経由の SSH 接続とゲストスクリプト — `src/ssh.rs`, `src/guest_script.rs`

[English](../../omvm_internals/08-ssh-and-guest-scripts.md) | 日本語

`omvm` におけるホストからゲストへの対話ログイン（`omvm ssh`）、コマンド実行（`omvm exec`）、ファイルコピー（`omvm cp`）、ポート転送（`omvm forward`）、ゲストスクリプト実行（`omvm run`）、そして Zed などの外部エディタからの接続は、すべて OpenSSH と `vsock` の上に構築されています。

本章では、`src/ssh.rs` と `src/guest_script.rs` を読み解き、OpenSSH の `ProxyCommand` を活用したオンデマンド自動起動、プロキシによる接続の中継、SSH エージェントとのバイナリプロトコル通信、そしてゲストスクリプトの安全な実行機構を解説します。

## 8.1 周辺知識：OpenSSH の `ProxyCommand`

通常、`ssh user@host` を実行すると、OpenSSH クライアントは DNS や `/etc/hosts` で `host` の IP アドレスを引き、TCP の 22 番ポートへソケット接続（`connect(2)`）を行います。

しかし `~/.ssh/config` に `ProxyCommand` を指定すると、OpenSSH はネットワーク接続を一切行わず、代わりに指定されたコマンドをサブプロセスとして起動し、そのサブプロセスの「標準入力」と「標準出力」をそのまま通信路として使って SSH プロトコルのハンドシェイクを始めます。

`omvm` は VM ごとに `$OMVM_HOME/<VM名>/ssh_config` を生成し、ユーザーが `~/.ssh/config` に `Include ~/.local/share/omvm/*/ssh_config` と1行書いておくだけで、`ssh <VM名>.omvm` や `zed ssh://<VM名>.omvm/...` が自動的に `omvm __proxy` を呼び出して `<VM名>/ssh.sock`（ゲストの vsock 22 番ポート）へ繋がる仕組みを作っています。

## 8.2 VM 専用 `ssh_config` の生成と OpenSSH の起動（`src/ssh.rs`）

まず、`src/ssh.rs` の `config` 関数が生成する `ssh_config` の内容を見てみましょう。

```rust
// src/ssh.rs
fn config(vm: &Vm, config_dir: &Path) -> Result<String> {
    let alias = vm.ssh_alias();
    let executable = ssh_path(&invoked_executable()?)?;
    let state = ssh_path(vm.state())?;
    let config_dir = ssh_path(config_dir)?;
    let name = vm.name();
    let known = ssh_path(&vm.known_hosts())?;
    let key = ssh_path(&vm.client_key())?;
    let user = base::USER;
    Ok(format!(
        "Host {alias}
    User {user}
    ProxyCommand \"{executable}\" __proxy \"{state}\" \"{config_dir}\" {name}
    IdentityFile \"{key}\"
    IdentitiesOnly yes
    PreferredAuthentications publickey
    Ciphers ^aes128-gcm@openssh.com,aes256-gcm@openssh.com
    KexAlgorithms -ecdh-sha2-nistp256
    ForwardAgent no
    StrictHostKeyChecking yes
    HostKeyAlias {alias}
    UserKnownHostsFile \"{known}\"
    GlobalKnownHostsFile /dev/null
"
    ))
}
```

設定の各行には明確な意図があります。

- `ProxyCommand` の絶対パス埋め込み：
  Zed などの GUI エディタから SSH 接続が行われるとき、GUI アプリはターミナルの環境変数（`OMVM_HOME` や `OMVM_CONFIG_DIR`、`~/.cargo/bin` を含む `PATH`）を引き継いでいないことがよくあります。そのため、`omvm` が起動された時点のパス（`executable`）、状態ディレクトリ（`state`）、設定ディレクトリ（`config_dir`）をすべてフルパスで `ProxyCommand` に焼き込んでいます。
  なお、`invoked_executable()` は `std::env::current_exe()` のようにシンボリックリンクを解決せず、起動コマンド（`argv[0]` と `PATH`）から見つけたパス（たとえば `/opt/homebrew/bin/omvm`）をそのまま使います。もし Homebrew のリンク先である `/opt/homebrew/Cellar/omvm/0.4.1/bin/omvm` に解決してしまうと、`brew upgrade` で 0.4.2 に上げた後に停止中 VM の `ssh_config` 内のパスがリンク切れになってしまうからです。
- ホスト鍵のピン留め（`StrictHostKeyChecking yes`, `UserKnownHostsFile`）：
  ローカル VM でよくある悩みは、同名で VM を作り直したときに `~/.ssh/known_hosts` のホスト鍵不一致エラーが出ることです。といって `StrictHostKeyChecking no` にすると毎回警告が出たりセキュリティ機能が弱まったりします。`omvm` は `create` 時にホスト鍵ペアもホスト側で事前生成し、VM ディレクトリ内の専用 `known_hosts` に書き込んで `UserKnownHostsFile` でそこだけを参照させます。これにより、ユーザーの `~/.ssh/known_hosts` を一切汚さずに、`StrictHostKeyChecking yes` で初回から確認プロンプトなしの厳密な検証が行えます。
- 暗号スイートの優先順位（`Ciphers ^aes128-gcm@openssh.com,...`）：
  OpenSSH の既定では `chacha20-poly1305` が優先されることがありますが、Apple シリコンや現代の x86_64 CPU はハードウェアの AES 暗号命令を備えているため、`aes128-gcm` を先頭（`^`）に置くことで `omvm cp` のスループットを向上させています。
- `ecdh-sha2-nistp256` の除外（`KexAlgorithms -ecdh-sha2-nistp256`）：
  macOS は `/etc/ssh/crypto.conf` で `KexAlgorithms ^ecdh-sha2-nistp256` を指定しているため、`ssh <VM>.omvm` ではポスト量子の鍵交換ではなくこれが選ばれます。外すと OpenSSH の既定の順序に戻り、OpenSSH 10.0 以降は `mlkem768x25519-sha256`、9.x は `sntrup761x25519-sha512` が選ばれます。`^mlkem768x25519-sha256` と書かないのは、この名前を知らない古いクライアントが設定エラーになるためです。`omvm ssh`、`run`、`cp` は `-F` を渡すので `/etc/ssh` を読まず、もとから影響を受けません。
- `ForwardAgent no`：
  OpenSSH 標準の `-A`（エージェント転送）は使いません。`omvm` の `--ssh-agent` 機能は、SSH セッションごとにソケットを作るのではなく、vsock（ポート 6001）を通じてゲストの固定パス `/run/ssh-agent.sock` に常時中継するため、SSH 接続のありなしに関わらず（たとえば `start.d` フックやコンテナ内からでも）一貫してエージェントを利用できます。

また、`omvm ssh` や `omvm cp` が OpenSSH クライアントを起動する `client` 関数と `scp` 関数にも高速化と互換性の工夫があります。

```rust
// src/ssh.rs
pub fn scp(vm: &Vm, host: &str, guest: &str, upload: bool) -> Command {
    let mut cmd = client("scp", vm);
    let guest = format!("{}:{guest}", vm.ssh_alias());
    // scp takes a colon before any slash as the end of a host name.
    let local = if host.contains(':') && !host.starts_with('/') {
        format!("./{host}")
    } else {
        host.to_owned()
    };
    let (from, to) = if upload {
        (&*local, &*guest)
    } else {
        (&*guest, &*local)
    };
    if scp_has_sftp_options() {
        cmd.args(["-X", "buffer=261120", "-X", "nrequests=128"]);
    }
    cmd.args(["-r", "--", from, to]);
    cmd
}

/// Whether scp has `-X`, which older OpenSSH, such as Ubuntu 22.04's, rejects.
fn scp_has_sftp_options() -> bool {
    // Without arguments, scp prints its usage.
    Command::new("scp")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stderr).contains("[-X "))
}

fn client(program: &str, vm: &Vm) -> Command {
    let mut cmd = Command::new(program);
    // OpenSSH runs ProxyCommand through $SHELL -c; avoid user login shells such as zsh.
    cmd.env("SHELL", "/bin/sh");
    cmd.arg("-F").arg(config_path(vm.dir()));
    // ...
```

OpenSSH は `ProxyCommand` を実行する際、環境変数 `$SHELL -c "..."` を呼び出します。普段ユーザーが重厚な設定（プラグインなど）を含む `zsh` や `fish` を使っていると、それだけで数ミリ秒〜数十ミリ秒をロスするため、`cmd.env("SHELL", "/bin/sh")` で軽量な `/bin/sh` を強制しています。

また、近年の `scp` コマンドは内部で SFTP プロトコルを使っており、既定では 32 KiB チャンク・64 並列リクエストですが、`-X buffer=261120 -X nrequests=128`（約 256 KiB チャンク・128 リクエスト）を指定することで、`vsock` 越しの大容量コピーを高速化できます。ただし Ubuntu 22.04 などの古い OpenSSH に付属する `scp` には `-X` オプションが存在しないため、`scp_has_sftp_options()` で引数なし実行時の usage に `[-X ` が含まれるかを確認してから付与しています。そして最後は子プロセスを `spawn` して待つのではなく、`cmd.exec()`（`execvp`）で `omvm` プロセス自身を `ssh` / `scp` に置き換えて終了します。

## 8.3 オンデマンド起動と中継（`commands::proxy`, `relay_ready`）

OpenSSH から `omvm __proxy STATE CONFIG NAME` が呼ばれたときの処理（`src/commands/remote.rs` の `proxy`）を見てみましょう。

```rust
// src/commands/remote.rs
pub fn proxy(state: &Path, config_dir: &Path, name: &str) -> Result<()> {
    let vm = Vm::load(state, name)?;
    let socket = vm.ssh_socket();
    // Without the lock, which unrelated commands may hold for long, for a VM that answers.
    if let Some(ready) = ssh::connect_ready(&socket) {
        return ssh::relay_ready(ready);
    }
    let vm = vm.lock()?;
    // The command that held the lock may have started the VM, perhaps in rescue mode.
    if let Some(ready) = ssh::connect_ready(&socket) {
        drop(vm);
        return ssh::relay_ready(ready);
    }
    lifecycle::start(&vm, false, config_dir)?;
    drop(vm);
    ssh::relay_guest(&socket)
}
```

1. ファストパス（ロックなし接続）：
   まずライフサイクルロックを取らずに `ssh::connect_ready(&vm.ssh_socket())` を試みます。`<VM>/ssh.sock` に接続でき、かつゲストの `sshd` から最初のバイト列（グリーティングバナー `SSH-2.0-...`）が返ってくれば、VM はすでに起動完了しています。そのまま `ssh::relay_ready(ready)` へ進むため、他の処理とロックで競合することなく最短時間で接続できます。
2. スローパス（自動起動）：
   ソケットが存在しないか接続が拒否された場合は、ライフサイクルロックを取得してもう一度接続します。ロックを持っていたコマンドが VM を起動した可能性があるためです。それでも応答がなければ、`lifecycle::start` で VM を起動します。ワーカーが `SIGTERM` を受けた後など、自ら停止中の VM はまだ起動中と判定されるため、`start` は停止を待ってから起動します。起動時に `start` がプライベートネットワークの `/etc/hosts` の世代を記録します。`proxy` はロックを解放し、`ssh::relay_guest` で中継に入ります。

続いて、接続を中継する `relay_ready`（`src/ssh.rs`）を見てみましょう。

```rust
// src/ssh.rs
pub fn relay_ready(ready: Ready) -> Result<()> {
    let Ready { stream, first } = ready;
    sys::set_stream_buffers(&stream);
    let upstream = stream.try_clone()?;
    // Unbuffered handles: SSH must see each chunk as soon as it arrives.
    let stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    thread::Builder::new().spawn(move || {
        let _ = relay(stdin, &upstream);
        let _ = upstream.shutdown(Shutdown::Write);
    })?;
    let result = stdout
        .write_all(&first)
        .and_then(|()| relay(&stream, stdout));
    match result {
        // SSH closes the pipe once its session ends.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}
```

標準入力からゲストへの中継は別スレッドが、ゲストの出力から標準出力への中継はメインスレッドが担います。どちらも、単純なブロッキングの読み書きループである `relay` を使います。

```rust
// src/ssh.rs
fn relay(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buf = vec![0; RELAY_CHUNK];
    while let n @ 1.. = read_chunk(&mut from, &mut buf)? {
        to.write_all(&buf[..n])?;
    }
    Ok(())
}
```

`io::copy` は使いません。Linux ではパイプとソケットの間を splice で転送し、このプロキシを通る SSH のハンドシェイクが止まったためです。

## 8.4 SSH エージェントプロトコルの直接クエリ（`agent_has_keys`）

`--ssh-agent` が有効な VM を作成・起動するとき、ホストの SSH エージェントに鍵が1つも登録されていない（または `SSH_AUTH_SOCK` が無効な）状態で起動してしまうと、ユーザーがゲスト内で `git clone` や `git push` をした段階になって初めて権限エラーに気づくことになります。そのため、`omvm` は起動前にホストの SSH エージェントに鍵が入っているかを確認します。

外部コマンド `ssh-add -L` を子プロセスとして実行すると、プロセスの `fork` + `exec` に数ミリ秒かかります。実は SSH エージェントのプロトコル（RFC draft-miller-ssh-agent）は非常に単純なため、`src/ssh.rs` の `agent_has_keys` では `SSH_AUTH_SOCK` の Unix ソケットに直接バイナリメッセージを送って確認しています。

```rust
// src/ssh.rs
/// Queries an SSH agent socket directly with `SSH_AGENTC_REQUEST_IDENTITIES`.
fn agent_has_keys(socket: &Path) -> Result<()> {
    const REQUEST_IDENTITIES: [u8; 5] = [0, 0, 0, 1, 11];
    const IDENTITIES_ANSWER: u8 = 12;
    const TIMEOUT: Duration = Duration::from_secs(5);
    let mut stream = UnixStream::connect(socket)?;
    sys::set_read_timeout(&stream, TIMEOUT)?;
    sys::set_write_timeout(&stream, Some(TIMEOUT))?;
    stream.write_all(&REQUEST_IDENTITIES)?;
    let mut prefix = [0u8; 5];
    stream.read_exact(&mut prefix)?;
    let [a, b, c, d, kind] = prefix;
    if kind != IDENTITIES_ANSWER || u32::from_be_bytes([a, b, c, d]) < 5 {
        return Err(err("unexpected SSH agent reply"));
    }
    let mut count = [0u8; 4];
    stream.read_exact(&mut count)?;
    if u32::from_be_bytes(count) == 0 {
        return Err(err("the agent has no identities"));
    }
    Ok(())
}
```

SSH エージェントプロトコルのメッセージは「4バイトのビッグエンディアン長 ＋ 1バイトのメッセージ型 ＋ ペイロード」で構成されます。

- リクエスト：`[0, 0, 0, 1, 11]`（長さ 1、型 `11` = `SSH_AGENTC_REQUEST_IDENTITIES`）を送信します。
- レスポンス：先頭 5 バイトを読み、5バイト目が `12`（`SSH_AGENT_IDENTITIES_ANSWER`）であること、そして続く 4 バイトのビッグエンディアン整数（登録されている鍵の個数 `nkeys`）が 1 以上であることを確認します。これだけで外部プロセスの起動なしに、マイクロ秒単位で鍵の有無を判定できます。

VM の起動後は、ワーカーの `src/vmm/agent.rs` がゲストの要求を vsock の 6001 番ポートからホストのエージェントへ中継します。エージェントからは中継がローカルのクライアントに見えるため、そのまま通すと鍵の削除や、ホストでの PKCS#11 ライブラリの読み込みまで要求できてしまいます。そこで通すのは、鍵の一覧と署名の要求、そして宛先制限付きの鍵に必要な `session-bind@openssh.com` 拡張だけです。それ以外には中継自身が `SSH_AGENT_FAILURE` を返します。

## 8.5 ゲストスクリプトの実行とセットアップロック（`src/guest_script.rs`）

最後に、`~/.config/omvm/init.sh` や `omvm run NAME SCRIPT [ARG...]` を実行する `src/guest_script.rs` を見てみましょう。

ゲスト側にスクリプトファイルをコピーしてから実行するのではなく、SSH のリモートコマンド引数としてスクリプト全文をクォートして渡し、メモリ上で直接 `/bin/sh -c` に実行させます。そのため、ホスト側の `~/.config/omvm/scripts/docker.sh` などを書き換えれば、既存のどの VM に対しても即座に最新のスクリプトが適用されます。

```rust
// src/guest_script.rs
fn setup_command(script: &str, args: &[String]) -> String {
    let source = format!("{PRELUDE}{script}");
    let mut command = format!(
        "exec /bin/sh -c {} omvm-setup {} {}",
        guest::Quoted(LOCKED),
        guest::Quoted(&format!("{}/setup.lock", guest::STAGE_DIR)),
        guest::Quoted(&source)
    );
    guest::append_args(&mut command, args);
    command
}

const LOCKED: &str = r#"
exec 9>"$1" || exit
flock -w 2 9 || { echo 'omvm: waiting for start.d hooks or another omvm run' >&2 && flock 9; } || exit
source=$2
shift 2
/bin/sh -c "$source" omvm-setup "$@" 9>&-
exit $?
"#;

const PRELUDE: &str = r#"
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
"#;
```

ここで `LOCKED` スクリプトが行っている制御に注目してください。

1. ゲスト内の `/run/omvm/setup.lock` をファイルディスクリプタ 9 番として開き、`flock` で排他ロックを取ります。まず `flock -w 2 9` で 2 秒待ち、まだ取れなければ標準エラーに「`omvm: waiting for start.d hooks or another omvm run`」と表示してからブロッキングの `flock 9` で待ちます。これにより、第3章で見た `/etc/omvm/start.d/*` の起動フックや、別端末で実行中の `omvm run` と `apt` のロックなどが衝突するのを防いでいます。
2. スクリプト本体を実行する子シェル `/bin/sh -c "$source" omvm-setup "$@" 9>&-` を呼ぶ際、末尾に `9>&-` を付けてディスクリプタ 9 番を閉じています。また、子シェルの前に `exec` を付けず、後ろに `exit $?` を書いています（もし最後のコマンドだとシェルが最適化で自動的に `exec` してしまうことがあるため、`exit $?` でそれを抑止しています）。
   なぜでしょうか。たとえば `scripts/docker.sh` のように、スクリプトの中で `dockerd` や `containerd` といったバックグラウンドデーモンを起動する場合、もしデーモンに FD 9（`setup.lock`）や SSH の標準入出力パイプが引き継がれてしまうと、スクリプトが終わってもロックが永遠に解放されず、SSH セッションも切断されなくなってしまいます。外側のシェルだけが FD 9 を握り、内側のスクリプトには `9>&-` で渡さないことで、この問題を確実に防いでいます。

また、`init.sh` を実行する `provision_command` では、通常の `__proxy` ではなく `ssh::command_running(vm, Some(worker))`（内部で `omvm __ssh_relay <socket> <worker_pid>` を `ProxyCommand` に指定する）を使っています。`relay_worker` は接続前に「指定された `worker_pid` を持つワーカーが今も同じ VM を動かしているか」をライフサイクルロックの下で確認するため、`init.sh` を始める直前に別端末から VM が再起動された場合でも、誤って別のブートインスタンスに繋いでしまうことがないよう守られています。
