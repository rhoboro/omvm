# 第10章 CLI の構造、システムユーティリティ、パフォーマンス最適化 — `src/args.rs`, `src/commands.rs`, `src/completion.rs`, `src/sys.rs`, `src/parallel.rs`

[English](../../omvm_internals/10-cli-and-performance.md) | 日本語

最終章となる本章では、ユーザーが直接触れる CLI の引数パーサとシェル補完、複数 VM を操作する際の並列処理とデッドロック防止、Linux と macOS のシステムコール差分を吸収する基盤モジュール、そして本プロジェクト全体を貫くパフォーマンスエンジニアリングの手法を解説します。

## 10.1 外部クレートを使わない引数パーサとシェル補完（`src/args.rs`, `src/completion.rs`）

Rust の CLI ツールでは `clap` などのパーサクレートを使うのが一般的ですが、`omvm` はコンパイル時間の短縮、バイナリサイズの最小化、そしてエラーメッセージや挙動の完全な制御のために、`src/args.rs`（約350行）で独自の引数パーサを実装しています。

### `Args` と `SharedFlags` による型安全なパース（`src/args.rs`）

`SharedFlags::parse` は `create` と `update` に共通するオプションを読み取ります。作成時の `--image` などは `CreateOptions::parse`、更新時の `--remove-port` などは `UpdateOptions::parse` が処理します。

```rust
// src/args.rs
fn split_option(flag: &str) -> (&str, Option<&str>) {
    match flag.split_once('=') {
        Some((key, value)) if key.starts_with("--") => (key, Some(value)),
        _ => (flag, None),
    }
}

/// Sets the `--NAME` / `--no-NAME` pair, which cannot be used together.
fn set(switch: &mut Option<bool>, on: bool, name: &str) -> Result<()> {
    if *switch == Some(!on) {
        return Err(err(format!(
            "--{name} and --no-{name} cannot be used together"
        )));
    }
    *switch = Some(on);
    Ok(())
}
```

- `split_option` によって、`--cpu 2` のように空白で区切る形式と `--cpu=2` のように `=` で繋ぐインライン形式の両方を自然に扱います。また、`let switch = inline.is_none();` を検査することで、`--nat=foo` のように値を取らないスイッチに誤って `=` が付けられた場合を弾いています。
- `set` 関数は `--nat` と `--no-nat` のような相反するフラグが同時に指定された場合に即座にエラーにします。同じフラグが2回指定された場合（`--nat --nat`）は許容します。
- `CreateOptions::parse` は環境変数ルックアップ関数 `env: impl Fn(&str) -> Option<OsString>` を引数として受け取る設計（依存性の注入）になっています。これにより、単体テストでプロセスのグローバルな環境変数を書き換える（Rust 2024 エディションでは `std::env::set_var` はマルチスレッド下で `unsafe` です）ことなく、純粋なクロージャを渡してあらゆる環境変数の組み合わせを安全にテストしています。

### ヘルプとシェル補完（`src/usage.rs`、`src/completion.rs`）

`USAGE` はコマンドごとのヘルプを定義します。補完はここからコマンド名とオプション名を取り出します。`value_label` はオプションの直後にあるプレースホルダ（`--cpu COUNT` の `COUNT` など）を返します。引数解析は値がないときのエラーに、補完は値を待つかの判定に使います。ヘルプに載せていない `--port` も `-p` と同じ扱いです。

```rust
// src/usage.rs
fn option_name(word: &str) -> &str {
    word.trim_matches(['[', ']', '(', ')', '|', '.'])
}

pub fn options(command: &str) -> impl Iterator<Item = &'static str> {
    entry(command)
        .unwrap_or_default()
        .split_whitespace()
        .map(option_name)
        .filter(|&word| word.starts_with('-') && word != ALL)
}

pub fn canonical(option: &str) -> &str {
    match option {
        "--port" => "-p",
        _ => option,
    }
}

/// The placeholder after `option` in USAGE, if it takes a value.
pub fn value_label(option: &str) -> Option<&'static str> {
    USAGE.iter().find_map(|text| {
        let words: Vec<_> = text.split_whitespace().collect();
        words.windows(2).find_map(|pair| {
            let [opt, label] = [pair[0], pair[1]];
            if option_name(opt) != option || !label.starts_with(|c: char| c.is_ascii_uppercase()) {
                return None;
            }
            let label = label.strip_suffix("...").unwrap_or(label);
            if opt.starts_with('[') {
                return label.strip_suffix(']').or(Some(label));
            }
            Some(label)
        })
    })
}
```

VM・イメージ・ネットワークの名前を補完するとき、`completion.rs` は状態ディレクトリを作成せず、ロックも取得しません。

## 10.2 サブコマンドのオーケストレーションと並列処理（`src/commands.rs`, `src/parallel.rs`）

`src/commands.rs` は、各モジュールを組み合わせてユーザーのコマンドを実行します。ここで特に注目したい3つの設計を見てみましょう。

### 1. `update` における事前検証と部分適用時の正確な報告

`omvm update` は、停止中の VM に対して「ディスクリサイズ」「設定ファイル（`config`）の更新」「所属ネットワークの変更」を順番に適用します。もしネットワーク名が無効だったり、ネットワークのサブネットに空きアドレスがなかったりする場合に、先に数秒かけてディスクをリサイズして設定を保存したあとで失敗すると不便です。

```rust
// src/commands.rs
pub fn update(state: &Path, name: &str, options: &UpdateOptions) -> Result<()> {
    let guard = lock::lifecycle(state, name)?;
    let vm = Vm::load(state, name)?;
    if vm.running()? {
        return Err(err("stop the VM before updating it"));
    }
    let current = vm.config()?;
    let mut config = current.clone();
    // Before anything is saved, so invalid settings or networks change nothing.
    options.apply(&mut config)?;
    if let Some(nets) = options.networks() {
        // On a copy, which also finds networks without a free address.
        Networks::load(state)?.set(name, nets, |vm| network::sync::applied(state, vm))?;
    }
    let changed = (config != current).then_some(&config);
    let change = apply_update(&vm, options, changed, &guard)?;
    display::print_settings(&vm, &config);
    drop(guard);
    match change {
        Some(change) => change.sync(state),
        None if options.networks().is_some() => network::sync::retry(state, name),
        None => Ok(()),
    }
}
```

そこで、ディスクやファイルを一切触る前に、メモリ上の `config` と `Networks` のコピーに対して `options.apply` と `set` を走らせて事前検証しています。それでもなお、2つ目のディスクのリサイズ中などにディスクフル等で失敗した場合には、`with_applied` 関数によって「失敗する前に適用完了したディスクリサイズ（`Applied before failure: overlay=40 GiB`）」をエラーメッセージに明記するようになっています。

### 2. スコープ付きスレッドによる上限付き並列マップ（`src/parallel.rs`）

`omvm create` での複数ディスク・SSH 鍵の同時生成や、`omvm stop --all` / `delete --all` での複数 VM の同時停止、プライベートネットワークの `/etc/hosts` 同期では、「最大 N 個のスレッドでスライスの要素を並列処理し、結果を元の順序で受け取る」という処理が必要になります。

これを実装しているのが `src/parallel.rs` です。

```rust
// src/parallel.rs
/// Runs `run` on each of `items`, up to `limit` at a time, and returns the results in
/// the order of `items`.
pub fn map<T: Sync, R: Send>(items: &[T], limit: usize, run: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut results = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(i) else {
                return results;
            };
            results.push((i, run(item)));
        }
    };
    let mut results: Vec<(usize, R)> = thread::scope(|scope| {
        let workers: Vec<_> = (0..items.len().min(limit))
            .map(|_| scope.spawn(worker))
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("parallel worker panicked"))
            .collect()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}
```

- `std::thread::scope`（スコープ付きスレッド）を使うことで、ローカル変数の参照（`items` やクロージャ `run`、`next`）を `'static` ライフタイムを要求せずにワーカースレッドへ直接借用させることができます。
- 固定的なチャンク分割ではなく、`AtomicUsize::fetch_add` によるワークスティーリング（早く終わったスレッドが次のインデックス `i` を取りに行く方式）を採っているため、停止に時間がかかる VM（Docker 入りなど）とすぐ止まる VM が混在していても、遊んでいるスレッドが出ず最短時間で完了します。

### 3. `delete --all` における一括ロックと状態変化の合成

`omvm delete --all`（`-f` なし）は、「もし1台でも起動中の VM があれば、1台も削除せずにエラーを返す」という仕様です。

もし1台ずつロックを取って確認・削除していくと、最初の数台を削除したあとで「最後の VM が起動中だった」と発覚し、中途半端に数台だけ消えてしまう（あるいは確認した直後に別プロセスが VM を起動してしまう）ことになります。

```rust
// src/commands.rs
pub fn delete_all(state: &Path, force: bool) -> Result<()> {
    // Hold every lock, so that no VM starts after the check.
    let vms = lock_each(state)?.collect::<Result<Vec<_>>>()?;
    if !force {
        let mut running = vec![];
        for (vm, _) in &vms {
            if vm.running()? {
                running.push(vm.name());
            }
        }
        if !running.is_empty() {
            return Err(err(format!(
                "running VMs: {}; stop them first or use delete --all -f",
                running.join(", ")
            )));
        }
    }
    // Only stopping waits; the removals stay in order, so their changes add up.
    let released = parallel::map(&vms, parallel_stops(), |(vm, guard)| {
        release(vm, force, guard).map_err(|e| e.to_string())
    });
    let mut changes = vec![];
    let mut failures = vec![];
    for ((vm, _), released) in vms.iter().zip(released) {
        match released.and_then(|()| remove(vm).map_err(|e| e.to_string())) {
            Ok(removed) => {
                changes.extend(removed);
                println!("{}", vm.name());
            }
            Err(e) => failures.push(format!("{} ({e})", vm.name())),
        }
    }
    drop(vms);
    lifecycle::sweep_stale_binaries(state);
    let synced = changes
        .into_iter()
        .reduce(Change::then)
        .map_or(Ok(()), |change| change.sync(state));
    match (failed("could not delete", failures), synced) {
        (Err(deleted), Err(synced)) => Err(err(format!("{deleted}; {synced}"))),
        (deleted, synced) => deleted.and(synced),
    }
}
```

1. まず `lock_each` によって、辞書順にすべての VM のライフサイクルロックをまとめて取得し、`vms` ベクタに保持します。これで完了するまでどの VM も勝手に起動・変更されなくなります。
2. `-f` なしの場合は全 VM の `running()` を検査し、1台でも動いていれば何も消さずに戻ります。
3. 時間のかかる停止処理（`release`）だけを `parallel::map`（並列数はホスト CPU 数の半分 `parallel_stops()`）で並列実行します。
4. ディレクトリ削除と `networks.conf` からの離脱（`remove`）は順番に行い、得られたネットワーク変更 `Change { before, after }` を `Change::then` で1つの大きな差分（最初の `before` と最後の `after`）に畳み込み（`reduce`）ます。そして全ロック `vms` を解放した後に、1回だけ `change.sync(state)` を呼ぶことで、万一削除に失敗して生き残った VM がいた場合でも `/etc/hosts` の更新を1回で済ませています。

## 10.3 Linux と macOS のシステムコール差分吸収（`src/sys.rs`）

Linux と macOS はどちらも POSIX 準拠の Unix 系 OS ですが、ソケットの境界条件の挙動には細かな違いがあります。`src/sys.rs` はそれらの差異を吸収し、上位モジュールが OS を意識せずに済むようにしています。

```rust
// src/sys.rs
/// macOS fails with EINVAL once both directions have closed, when reads and writes no
/// longer block.
pub fn set_read_timeout(stream: &UnixStream, timeout: Duration) -> io::Result<()> {
    except_on_macos(libc::EINVAL, stream.set_read_timeout(Some(timeout)))
}

/// Fails as [`set_read_timeout`] does.
pub fn set_write_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    except_on_macos(libc::EINVAL, stream.set_write_timeout(timeout))
}

/// macOS fails with ENOTCONN once writing has been shut down or the peer has closed, when
/// the peer has already seen the end or is gone.
pub fn shutdown_write(stream: &UnixStream) -> io::Result<()> {
    except_on_macos(libc::ENOTCONN, stream.shutdown(Shutdown::Write))
}

fn except_on_macos(errno: libc::c_int, result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if cfg!(target_os = "macos") && e.raw_os_error() == Some(errno) => Ok(()),
        result => result,
    }
}
```

- ソケットタイムアウト設定時の `EINVAL`：
  Linux では、通信相手（ピア）がすでに接続を閉じた後の `UnixStream` に対して `setsockopt(SO_RCVTIMEO / SO_SNDTIMEO)` を呼んでも成功し、続く `read` で `0`（EOF）が返ります。しかし macOS（XNU カーネル）では、両方向が閉じたソケットに対してタイムアウトを設定しようとすると `EINVAL`（Invalid argument）エラーを返します。タイムアウトを設定する目的は「続く `read` や `write` が無限にブロックするのを防ぐこと」であり、すでに閉じているならブロックすることはあり得ないため、macOS での `EINVAL` を正常（`Ok(())`）として扱っています（なお、タイムアウト値に `0` を渡したときの `EINVAL` は Rust 標準ライブラリ側でシステムコール前に弾かれるため、そのままエラーになります）。
- `shutdown(SHUT_WR)` 時の `ENOTCONN`：
  同様に、すでに片方向クローズ済み、またはピアが切断済みのソケットに対して `shutdown(Shutdown::Write)` を呼んだとき、macOS は `ENOTCONN` を返します。ホストアクションのキャンセル（複数回呼ばれる可能性がある）などでこれが失敗扱いにならないよう吸収しています。

## 10.4 パフォーマンスエンジニアリングの体系

最後に、これまでの章で個別に見てきた高速化の工夫を、システム全体のパフォーマンス設計という視点から振り返ってみましょう。

[performance.md](../performance.md) には、計測値と、採用した施策・採用しなかった実験が記録されています。各コマンドの時間の内訳は次のとおりです。

| 操作 | 主な内訳とボトルネック |
| --- | --- |
| `omvm list` | ディスクごとの `stat` 1回とバッファ出力 |
| `omvm stop`（最小構成） | `ctl.sock` 経由の停止とブロッキング `flock` による解放検知 |
| `omvm delete -f` | 剪定された起動用ルート（約30エントリ）の削除とワーカー終了待ち |
| `ssh NAME.omvm` | OpenSSH クライアントとゲスト `sshd` の暗号ハンドシェイク |
| `omvm image create`（稼働中） | `freeze.sock` 経由の `fsfreeze`（dirty page フラッシュ）と APFS `clonefile` |
| `omvm start`（最小構成） | カーネル初期化 ＋ ディスクマウント・ネットワーク設定 ＋ `sshd` 起動 |
| `omvm create --no-image` | テンプレートからのディスク複製・鍵生成（並列）＋ `start` |
| 停止中 VM への `ssh NAME.omvm` | `__proxy` による自動 `start` ＋ SSH ハンドシェイク |

これらの数値を達成しているアプローチは、大きく4つの原則に分類できます。

### 原則 1：VM ごと・起動ごとに変わらない処理の事前計算（Pre-computation）

- パッケージのインストールやユーザー作成は `omvm init`（`.base/`）で一度だけ行う。
- 既定サイズの ext4 フォーマット（`mke2fs`）は `.templates/` にキャッシュし、作成時は CoW クローンするだけに留める。
- 起動用ルート（Alpine minirootfs）から不要な約 370 ファイルを事前に削ぎ落とし、複製と削除のファイルシステム操作を最小化する。
- ワーカー用バイナリのハードリンクを VM ごとではなく `.bin/<dev>-<ino>-<mtime>/omvm` に共有し、macOS の初回 `exec` 署名検証キャッシュ（約 20 ms）を効かせる。

### 原則 2：クリティカルパス上の待ち時間の並列化（Parallelism）

- `omvm create`：クライアント鍵生成、ホスト鍵生成、`storage.img` 複製、`overlay.img` 複製、`base` 複製の5つの独立した処理をスレッドで並列実行する（直列なら約 130 ms かかる処理を約 45 ms に短縮）。
- `vmm::run`：`libkrun` を `dlopen` して VM コンテキストを構築する前に `omvm __nat` 子プロセスを起動し、ポートの確保を裏で進める。
- `guest/omvm-init`：`base.img`、`storage.img`、`overlay.img` の3つのマウントと、`/dev`・ネットワークインターフェースの設定をバックグラウンドジョブで同時に走らせる。
- `lifecycle::while_frozen`：ゲストが `overlay.img` を凍結（フラッシュ）している待ち時間の裏で、`root/` と `base.img` の複製を済ませる。

### 原則 3：プロセス生成（fork/exec）とシステムコールの削減

- ホストの SSH エージェント確認で `ssh-add -L` を `exec` せず、ソケットへ5バイトのリクエストを直接書く。
- `omvm ssh`、`exec`、`cp`、`run`、`forward` の最後は子プロセスを待たずに `execvp` でプロセスを置き換える。また OpenSSH が呼ぶシェルに `/bin/sh` を指定してユーザーのログインシェル初期化を回避する。
- ゲストの `pivot_root` 前に軽量な BusyBox とシェル組み込みの `printf` / `read` でファイル準備を済ませ、10 MB の uutils coreutils のロードや `cat` / `id` / `mktemp` の `fork` を避ける。
- 最小構成の VM では `/omvm-init services` のシェルすら経由せず、`pivot_root` から直接 `sshd` を `exec` する。
- シャットダウン時のプロセス走査をシェルの `/proc/[0-9]*` グロブと `[ -ef ]` テストだけで行い、マウント解除も1回の `umount` コマンドにまとめる。

### 原則 4：計測と「採用しない判断」の明確化

`docs/ja/performance.md` の末尾にある「採用しなかった実験」の表は、採用した施策以上に示唆に富んでいます。

- たとえば「OpenSSH の `ControlMaster` / `ControlPersist` を使えば2回目以降の SSH が 39 ms → 7〜16 ms になる」という実験結果がありますが、VM ごとにバックグラウンドプロセスと制御ソケットが残留するため、アーキテクチャの単純さを優先して不採用としています。
- また、「`stop --all` で全 VM を無制限に同時停止する」実験では、4 CPU の環境で 8 台同時に止めると CPU 競合によって直列の2倍以上遅くなる（2,062 ms → 5,375 ms）ことを計測で確認し、「ホスト CPU 数の半分（`parallel_stops`）」という適切な並列度を導き出しています。

---

以上で One More VM（`omvm`）の全コードベースの解説を終わります。ワークスペース全体の Rust コードとゲスト側のシェルスクリプトの中に、OS、ファイルシステム、TCP/IP ネットワーク、仮想化、プロセス制御の基礎原理がいかに無駄なく、そして堅牢に組み合わされているかを感じ取っていただけたなら幸いです。
