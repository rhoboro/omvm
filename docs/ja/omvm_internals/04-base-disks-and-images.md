# 第4章 ベースシステム、スパースディスク、イメージ管理 — `src/base.rs`, `src/base_build.rs`, `src/disk.rs`, `src/image.rs`, `src/atomic_dir.rs`

[English](../../omvm_internals/04-base-disks-and-images.md) | 日本語

前章では、ゲスト内部で3つのディスク（`base.img`、`overlay.img`、`storage.img`）と起動用ルート（`root/`）がどのようにマウントされるかを見ました。本章では視点をホスト側に移し、これらのディレクトリやディスクイメージがどのように作成・複製・リサイズ・保存されるのかを解説します。

特に注目したいのは、「途中で Ctrl-C や強制終了、OS クラッシュが起きても絶対に中途半端な状態（壊れたベースや壊れたイメージ）を残さない」というアトミック性の設計と、10 GiB や 20 GiB のディスクを一瞬で複製するファイルシステム機能の活用です。

## 4.1 周辺知識：スパースファイル、CoW クローン、ハードリンク、`fsfreeze`

実装を読む前に、ホスト OS のファイルシステムが提供する4つの重要な仕組みを整理します。

### 1. スパースファイル（Sparse File）

VM に 20 GiB のディスク（`overlay.img`）を割り当てるとき、本当にホストのディスク上にゼロを 20 GiB 分書き込むと、時間も容量も膨大に消費してしまいます。

Unix のファイルシステム（APFS、ext4、XFS、Btrfs など）は「スパースファイル（穴あきファイル）」をサポートしています。ファイルを新規作成して `ftruncate(2)`（Rust では `File::set_len`）でファイルサイズだけを 20 GiB に設定すると、ファイルシステムは「論理的な長さは 20 GiB だが、物理的なデータブロックはまだ1つも割り当てられていない（穴である）」と記録します。未割り当ての領域を読み出すと OS が自動的にゼロのバイト列を返し、実際にデータが書き込まれたブロックだけが物理ディスクから確保されます。

`src/disk.rs` の `usage` メソッドを見ると、この「論理サイズ」と「実使用量」を1回の `stat`（`fs::metadata`）から取得していることがわかります。

```rust
// src/disk.rs
pub fn usage(self, dir: &Path) -> io::Result<(Option<u32>, u64)> {
    let meta = fs::metadata(self.path(dir))?;
    Ok((capacity_gib(meta.len()), meta.blocks() * 512))
}
```

`meta.len()`（`st_size`）は見かけのファイルサイズ（20 GiB など）を返し、`meta.blocks()`（`st_blocks`）は実際にディスク上で割り当てられている 512 バイト単位のブロック数を返します。`omvm list` の `DISK/OVERLAY(GiB)` 列と `USED(GiB)` 列は、それぞれこの2つの値を表示しています。

### 2. Copy-on-Write（CoW）クローン（`clonefile` / `reflink`）

スパースファイルであっても、パッケージやビルド成果物を書き込んで数 GiB に膨らんだ `overlay.img` を `omvm image create` や `omvm create --image` で通常のファイルコピー（データを読み出して新しいブロックに書き込む）すると、数秒の時間と2倍のディスク容量がかかります。

モダンなファイルシステム（macOS の APFS、Linux の Btrfs や XFS など）は、ファイルのブロックを物理的にコピーせず、新しいファイルが元のファイルと同じ物理データブロックを参照するようにメタデータだけを作る「Copy-on-Write（CoW）クローン」機能を持っています。複製後にどちらかのファイルの一部が書き換えられたときだけ、その変更されたブロックが新しく割り当てられます。

- macOS（APFS）：`clonefile(2)` システムコールを使います。単一ファイルだけでなく、ディレクトリツリー丸ごと（`<VM>/root/` など）を1回のシステムコールで瞬時にクローンできます。
- Linux：`cp --reflink=auto --sparse=always` を使います。ファイルシステムが reflink（`FICLONE` ioctl）に対応していれば CoW クローンを行い、非対応（ext4 など）であればスパースファイルの「穴」を維持したまま通常のコピーにフォールバックします。

### 3. ハードリンク（Hard Link）とページキャッシュの共有

CoW クローンと似たものに「ハードリンク（`link(2)` / `fs::hard_link`）」があります。両者の違いは何でしょうか。

- CoW クローンは「独立した新しい inode（ファイルの実体）」を作ります。片方を書き換えてももう片方は変わりません。ただし、inode が別であるため、OS のメモリ上のキャッシュ（ページキャッシュ）は別々に管理されることがあります。
- ハードリンクは「既存の inode に対して別のファイル名（ディレクトリエントリ）を付ける」だけです。片方を書き換えるとすべてが変わってしまいますが、まったく同じ inode を指しているため、ホスト OS のカーネルは複数の VM がアクセスする `base.img` のページキャッシュをメモリ上で完全に1つに共有できます。

`omvm` では、作成後に二度と書き換えられない読み取り専用の `base.img` にはハードリンクを使い、VM ごとに書き換えられる `overlay.img` には CoW クローンを使うという適材適所の使い分けをしています。

### 4. ファイルシステムの凍結（`fsfreeze`）

停止中の VM であれば、`overlay.img` をそのままクローンすれば整合性の取れたイメージが作れます。しかし、稼働中の VM の `overlay.img` をホストからいきなりコピーすると、ゲストの Linux カーネルがメモリ上のキャッシュ（dirty page）にだけ持っていてまだディスクに書き出していないデータや、書きかけの ext4 トランザクションが含まれ、不完全なファイルシステムになってしまいます。

Linux カーネルには、マウント中のファイルシステムを一時的に静止させる `FIFREEZE` / `FITHAW` ioctl（コマンドラインでは `fsfreeze -f` と `fsfreeze -u`）があります。`fsfreeze -f` を実行すると、カーネルは以下の手順をアトミックに行います。

1. 新しい書き込みシステムコールをブロックして待たせる。
2. メモリ上の未書き出しデータ（dirty page）をすべてディスク（`virtio-blk` 経由でホストの `overlay.img`）へフラッシュする。
3. ext4 のジャーナルをコミットしてクリーンな状態にする。

この凍結状態でホスト側が `overlay.img` をクローンし、直後に `fsfreeze -u` で解凍すれば、VM を止めずに数ミリ秒の静止だけで、電源を切って保存したのと同等の完全なイメージを取得できます。

## 4.2 アトミックなディレクトリ・ファイル操作（`src/atomic_dir.rs`, `src/file.rs`）

ディスク操作の土台となっているのが、`src/file.rs` と `src/atomic_dir.rs` です。Unix ファイルシステムにおいて、同一ファイルシステム内の `rename(2)` システムコールはアトミック（不可分）であることが保証されています。つまり、リネームの途中でプロセスが死んでも「変更前」か「変更後」のどちらかしか存在せず、作りかけのファイルやディレクトリが本来の名前で見えることはありません。

### ファイルの置換と保存（`src/file.rs`）

```rust
// src/file.rs
pub fn replace(path: &Path, contents: &str) -> io::Result<()> {
    write_and_rename(path, contents, false)
}

pub fn save(path: &Path, contents: &str) -> io::Result<()> {
    write_and_rename(path, contents, true)
}

fn write_and_rename(path: &Path, contents: &str, sync: bool) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    // Left by an interrupted replacement, perhaps with another mode.
    remove_if_exists(Path::new(&tmp))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(contents.as_bytes())?;
        // fsync(2) rather than sync_all, which on macOS also flushes the drive's cache
        // (F_FULLFSYNC) and slowed `create` by about 10 ms.
        // SAFETY: fsync takes a descriptor that `file` keeps open.
        if sync && unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        fs::rename(&tmp, path)
    })();
    result.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}
```

一時ファイル `<path>.new` に書き込んでから `rename` しています。ここで `replace` と `save` が分かれているのには理由があります。

- `save`（`config` や `networks.conf` に使用）：ユーザーが変更した大切な設定です。もし `rename` だけ行って直後にホスト OS が電源断でクラッシュすると、メタデータの更新だけが先にディスクに載り、中身が 0 バイトのファイルになってしまうことがあります（ext4 の遅延割り当てなど）。そのため `rename` の前に `fsync` を呼んでデータをディスクへ送り出します。なお、Rust 標準ライブラリの `File::sync_all()` は macOS で `fcntl(F_FULLFSYNC)` を呼び出し、SSD コントローラのハードウェアキャッシュまでフラッシュして 10 ミリ秒近く待たされるため、あえて `libc::fsync` を直接呼んでいます。
- `replace`（`ssh_config` や `hosts-generation` に使用）：起動のたびに毎回書き直されるファイルです。万一ホスト OS がクラッシュしても次の起動時に再生成されるため、`fsync` を省いて高速に置き換えます。

### ディレクトリの公開・差し替え・削除（`src/atomic_dir.rs`）

VM ディレクトリ（`<VM名>/`）、イメージディレクトリ（`.images/<名前>/`）、ベースディレクトリ（`.base/`）はすべて複数のファイルを含むディレクトリです。これらを中途半端な状態で露出させないため、`src/atomic_dir.rs` は3つの操作を提供しています。

```rust
// src/atomic_dir.rs
const STAGING_PREFIX: &str = ".staging-";
const TRASH_PREFIX: &str = ".trash-";

/// Fills a private directory and renames it to `dest`, which is therefore never partial.
pub fn publish(
    dest: &Path,
    _shared: &StateGuard,
    fill: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    stage(dest, fill, |staged| fs::rename(staged, dest))
}

fn stage(
    dest: &Path,
    fill: impl FnOnce(&Path) -> Result<()>,
    commit: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<()> {
    sweep(dest.parent().expect("published directories have a parent"));
    let staged = dest.with_file_name(format!("{STAGING_PREFIX}{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&staged)?;
    let result = fill(&staged).and_then(|()| commit(&staged).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    result
}

/// Deletes `dir` after renaming it away, so an interruption never leaves it partial.
pub fn remove(dir: &Path) -> Result<()> {
    // Named after `dir`, so that trash that cannot be deleted does not keep the others.
    let name = dir.file_name().expect("removed directories have a name");
    let trash = dir.with_file_name(format!(
        "{TRASH_PREFIX}{}-{}",
        name.display(),
        std::process::id()
    ));
    remove_if_exists(&trash)?;
    fs::rename(dir, &trash)?;
    remove_if_exists(&trash).map_err(Into::into)
}
```

1. `publish`（新規作成）：まず同じ親ディレクトリ内に `.staging-<PID>` という隠しディレクトリを作り、クロージャ `fill` の中ですべてのディスクや設定ファイルを準備します。すべて成功したときだけ、最後に1回の `fs::rename` で本来の名前（`<dest>`）にします。途中でエラーや `SIGKILL` が起きても、本来の名前には何も作られず、残った `.staging-<PID>` は次回の `sweep` で自動的に掃除されます。
2. `remove`（削除）：ディレクトリ内のファイルを1つずつ消している最中に中断されると、一部だけファイルが欠損した壊れた VM ディレクトリが残ってしまいます。そこで、最初にディレクトリごと `.trash-<NAME>-<PID>` にリネームして表舞台から即座に消し去り、そのあとで中身を再帰的に削除します。
3. `replace` と `restore`（既存ディレクトリの差し替え、`.base/` で使用）：既存の `.base` を新しい `.base` で置き換える際、POSIX の `rename` は空でないディレクトリ同士の上書きができません。そのため、(a) 旧 `.base` を `.previous-.base` にリネームして退避し、(b) `.staging-<PID>` を `.base` にリネームし、(c) `.previous-.base` を削除する、という2段階のリネームを行います。もし (a) と (b) の間のほんの一瞬にプロセスが強制終了されたとしても、次回 `.base` を参照する `restore` 関数が「`.base` が存在せず `.previous-.base` がある」ことを検知し、自動的に `.previous-.base` を `.base` に戻して自己修復します。

## 4.3 ベースシステムの構築（`src/base_build.rs`, `guest/omvm-build`）

新しい VM を `--no-image`（または初期状態）で作るとき、毎回ネットワークから Ubuntu をダウンロードして `apt-get install openssh-server socat` を実行していたら、VM の作成に数十秒かかってしまいます。そこで `omvm` は、最初の1回（または `omvm init` 実行時）だけ `$OMVM_HOME/.base/` にベースシステムを構築し、以降の VM 作成ではそれを複製します。

では、どうやってホスト上で Linux の ext4 イメージ（`base.img`）の中に Ubuntu を展開し、`apt` でパッケージをインストールするのでしょうか。macOS ホストにはそもそも `ext4` をマウントする機能も `chroot` で Linux バイナリを動かす機能もありません。また Linux ホストであっても、一般ユーザー権限（root なし）では `mount` も `chown root:root` もできません。

`omvm` の答えは明快です。「使い捨ての小さな VM（`omvm __build`）を起動し、そのゲストの `root` 権限を使って空の `base.img` に Ubuntu をインストールさせる」のです。

```mermaid
sequenceDiagram
    participant Host as ホスト (omvm init / base_build::build_in)
    participant Builder as 使い捨て VM (omvm __build)
    participant Script as ゲスト (/omvm-build)

    Host->>Host: Alpine minirootfs と Ubuntu Base の tar.gz をダウンロード・SHA256 検証
    Host->>Host: Alpine を <staged>/root/ に展開、512 MiB の空 ext4 (base.img) を作成
    Host->>Builder: omvm __build <staged> を起動 (2 vCPU, 1024 MiB RAM, NAT 有効)
    Builder->>Script: /omvm-init として guest/omvm-build を実行
    Script->>Script: base.img を /mnt にマウントし、ubuntu.tar.gz を展開
    Script->>Script: chroot /mnt で apt update, upgrade, install openssh-server socat iproute2 sudo
    Script->>Script: ubuntu ユーザー作成、apt/dpkg 設定の最適化、umount & sync
    Script-->>Host: パッケージバージョンと "done" を標準出力に出力して終了
    Host->>Host: <staged>/root/ から不要なファイルを削除 (prune_boot_root)
    Host->>Host: atomic_dir::replace で .base/ として公開
```

`src/base_build.rs` の `build_in` と `prune_boot_root` を見てみましょう。

```rust
// src/base_build.rs
fn build_in(dir: &Path) -> Result<()> {
    let root = base::root(dir);
    fs::create_dir(&root)?;
    let inputs = root.join("build");
    fs::create_dir(&inputs)?;
    let tarball = inputs.join("alpine.tar.gz");
    eprintln!("base: downloading the Alpine {ALPINE_VERSION} boot root");
    download(&tarball, &alpine_url(), ALPINE.sha256)?;
    check_command(
        Command::new("tar")
            .arg("-xzf")
            .arg(&tarball)
            .arg("-C")
            .arg(&root),
    )?;
    // guest/omvm-build unpacks this onto the base disk.
    eprintln!("base: downloading Ubuntu Base {UBUNTU_VERSION}");
    download(&inputs.join("ubuntu.tar.gz"), &ubuntu_url(), UBUNTU.sha256)?;
    disk::format(&base::disk(dir), DISK_BYTES, base::LABEL)?;
    let (stdout, log) = run_builder(dir)?;
    vmm::remove_nat_files(dir)?;
    let stdout = String::from_utf8_lossy(&stdout);
    let Some(text) = stdout.trim_end().strip_suffix(base::DONE) else {
        for line in stdout.lines().chain(String::from_utf8_lossy(&log).lines()) {
            eprintln!("{}", printable(line));
        }
        return Err(err("building the Ubuntu base failed"));
    };
    fs::write(versions(dir), printable(text.trim()))?;
    base::mark_format(dir)?;
    fs::remove_dir_all(inputs)?;
    prune_boot_root(&root).map_err(Into::into)
}
```

ここで注意すべき点が2つあります。

1. `DONE` 文字列による完了確認：`libkrun` はゲストの init プロセスが異常終了してカーネルパニックを起こした場合でも、ホスト側のワーカープロセスを終了ステータス `0`（成功）で終了させるという性質があります。そのため、`child.wait()` の終了コードだけを信じると、ビルドが失敗したのに空や壊れた `base.img` が公開されてしまいます。そこで `guest/omvm-build` の一番最後の行で `echo "$DONE"`（`"done"`）を標準出力に出させ、ホスト側でその末尾を確認しています。
2. 起動用ルートの剪定（`prune_boot_root`）：Alpine minirootfs を展開すると約 400 個のファイルやディレクトリが作られます。この `root/` ディレクトリは VM やイメージを作るたびに複製し、削除するときに消す対象なので、エントリが多いほど削除に時間がかかります。そこで `prune_boot_root` によって、`/omvm-init` が実際に使う BusyBox アプレット（`BOOT_APPLETS` のシンボリックリンク）と `musl` C ライブラリ、マウントポイント用の空ディレクトリだけを残してすべて削除し、エントリ数を約 30 個に絞り込んでいます。同じリリースの他の施策と合わせて、`delete -f` は 38 ms から 14 ms になりました。

また、`guest/omvm-build` の中では、ゲストの Ubuntu 環境に対して今後のディスク消費と I/O 時間を劇的に減らす設定（`/etc/apt/apt.conf.d/90omvm` と `/etc/dpkg/dpkg.cfg.d/90omvm`）を書き込んでいます。

```sh
# guest/omvm-build (抜粋)
cat > /mnt/etc/apt/apt.conf.d/90omvm <<'APT'
Acquire::Retries "2";
Acquire::http::Timeout "30";
Acquire::https::Timeout "30";
// Keep package lists compressed and skip translations: they live in each VM's overlay.
Acquire::GzipIndexes "true";
Acquire::Languages "none";
// Build the package cache in memory instead of writing about 100 MB per apt-get update.
Dir::Cache::pkgcache "";
Dir::Cache::srcpkgcache "";
// apt-get otherwise keeps every downloaded .deb in /var/cache/apt/archives.
APT::Keep-Downloaded-Packages "false";
// dpkg uses force-unsafe-io, so this flush keeps packages intact if the VM dies right after.
DPkg::Post-Invoke { "sync"; };
APT
# dpkg otherwise syncs every unpacked file, which costs a host fsync per file.
echo force-unsafe-io > /mnt/etc/dpkg/dpkg.cfg.d/90omvm
```

通常、Ubuntu で `apt-get update` を1回実行すると、非圧縮のパッケージリストとバイナリキャッシュ（`pkgcache.bin`、`srcpkgcache.bin`）で約 100 MB 以上が `overlay.img` に書き込まれます。`GzipIndexes "true"` とキャッシュの無効化により、この無駄なディスク消費を抑えています。さらに、`dpkg` は既定では展開したファイル1つごとに `fsync` を発行するため、仮想ディスク越しではパッケージ導入が非常に遅くなります。そこで `force-unsafe-io` でファイルごとの同期を止め、代わりに `DPkg::Post-Invoke` で `dpkg` の実行完了ごとに1回だけ `sync` を呼ぶように構成しています。

## 4.4 スパースディスクの作成、テンプレート、リサイズ（`src/disk.rs`）

`src/disk.rs` は `overlay.img`（既定 20 GiB）と `storage.img`（既定 10 GiB）の作成・クローン・リサイズを担当します。

### `mke2fs` と `.templates/` キャッシュ

空の ext4 イメージを作る `format` 関数を見てみましょう。

```rust
// src/disk.rs
pub fn format(path: &Path, bytes: u64, label: &str) -> Result<()> {
    File::create(path)?.set_len(bytes)?;
    check_command(
        e2fs_command("mke2fs")
            .args(["-q", "-F", "-t", "ext4", "-m", "0", "-L", label])
            // A new sparse file reads as zeros, so zeroing the journal would only allocate it.
            .args(["-E", "lazy_journal_init=1"])
            .arg(path),
    )
}
```

- `-m 0`：ext4 は既定でディスク容量の 5% を root ユーザー専用の予約領域として確保しますが、開発用 VM では無駄になるため 0% にしています。
- `-E lazy_journal_init=1`：新規作成したスパースファイルは、未割り当て領域を読めば必ずゼロが返ります。もし `mke2fs` がジャーナル領域をゼロ埋め（初期化書き込み）してしまうと、その分の物理ブロック（数十〜数百 MiB）がホスト上で実際に確保されてしまいます。`lazy_journal_init=1` を付けることで、ジャーナルのゼロ書き込みを省き、スパースファイルを最小限のサイズに保っています。

さらに、`omvm create` で既定サイズのディスクを作る際、毎回 `mke2fs` プロセスを起動するコスト（数十ミリ秒）すら省くため、`Disk::create_from_template` は初回だけ `$OMVM_HOME/.templates/` にフォーマット済みの空イメージ（`overlay-20g-<VERSION>.img`、`storage-10g-<VERSION>.img`）を作り、2回目以降はそれを `clone` する仕組みになっています。

### ディスクのリサイズとコミットポイント

停止中の VM のディスクサイズを `omvm update NAME --disk 20 --overlay 40` で変更するとき、`e2fsck`（ファイルシステム検査）と `resize2fs`（ext4 の拡大・縮小）と `File::set_len`（ファイルサイズの変更）を実行する必要があります。もし元の `overlay.img` に対して直接 `resize2fs` を実行し、その途中でユーザーが Ctrl-C を押したらどうなるでしょうか。ディスクイメージが破損して二度とマウントできなくなる恐れがあります。

`Disk::resize` はそれを防ぐため、作業用クローン上でリサイズを行ってから最後に `rename` で差し替えます。

```rust
// src/disk.rs
    pub fn resize(self, vm: &LifecycleGuard, size_gib: u32) -> Result<bool> {
        let dir = vm.dir();
        if !self.needs_resize(dir, size_gib)? {
            return Ok(false);
        }
        let path = self.path(dir);
        let staged = dir.join(format!("{}.resize", self.name()));
        file::remove_if_exists(&staged)?;
        stage_image(&path, &staged, |copy| {
            clone(&path, copy)?;
            resize_in_place(copy, size_gib)
        })?;
        Ok(true)
    }

fn stage_image(dest: &Path, tmp: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let result = build(tmp).and_then(|()| fs::rename(tmp, dest).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn resize_in_place(path: &Path, size_gib: u32) -> Result<()> {
    let check = status(e2fs_command("e2fsck").args(["-f", "-p"]).arg(path))?;
    if !matches!(check.code(), Some(0 | 1)) {
        return Err(err(format!(
            "e2fsck exited with {check}; disk was not resized"
        )));
    }
    check_command(
        e2fs_command("resize2fs")
            .arg(path)
            .arg(format!("{size_gib}G")),
    )?;
    let image = OpenOptions::new().write(true).open(path)?;
    image.set_len(u64::from(size_gib) * GIB)?;
    image.sync_all().map_err(Into::into)
}
```

1. まず元のイメージを `<disk>.resize` に `clone` します（CoW 対応ファイルシステムなら一瞬で終わります）。
2. `<disk>.resize` に対して `e2fsck -f -p` を実行します（終了コード `0` はエラーなし、`1` は軽微な不整合を自動修復したことを意味するため、どちらも正常として扱います）。
3. `resize2fs` でファイルシステム構造を新サイズに変更し、続けて `set_len` でファイルの論理サイズを合わせます（縮小する場合は `resize2fs` が先、`set_len` が後でなければファイルシステム末尾のデータが切り落とされて壊れます。拡大する場合は `resize2fs` 自身がファイルを伸ばしますが、念のため `set_len` で正確な GiB 境界に揃えています）。
4. `sync_all()` でディスクにフラッシュした上で、最後に `fs::rename(&staged, &path)` で元のファイルと入れ替えます。

一方、`omvm create --image myimg --overlay 40` のように、まだ公開されていない新規 VM のステージングディレクトリ内でリサイズを行う場合は、失敗すればステージングディレクトリ全体が破棄されるため、`resize_unpublished` メソッドを使ってコピーを作らずに直接 `resize_in_place` を呼び出し、複製1回分のコストを節約しています。

## 4.5 稼働中 VM の凍結とイメージ保存（`src/image.rs`, `lifecycle::while_frozen`）

最後に、VM の状態を保存する `src/image.rs` の `save` 関数と、それを支える `src/lifecycle/mod.rs` の `while_frozen` 関数を見てみましょう。

```rust
// src/image.rs
pub fn save(vm: &vm::LockedVm, name: &str, shared: &StateGuard) -> Result<()> {
    let state = vm.state();
    let dest = path(state, name)?;
    if dest.exists() {
        return Err(err(format!("image {name} already exists")));
    }
    // The image records the current format, so its VM must have it too.
    vm.config()?;
    let running = vm.running()?;
    // The image would lack the provisioned marker and hold a half-provisioned system.
    if running && vm.provisioning()? {
        return Err(err("init.sh is running; wait for it to finish"));
    }
    file::create_private_dir(&dir(state))?;
    atomic_dir::publish(&dest, shared, |staged| {
        // The lifecycle lock keeps the base unchanged; only the overlay needs a freeze.
        let copy_base = || base::copy(vm.dir(), staged);
        let copy_overlay = || vm::copy_overlay(vm.dir(), staged);
        if running {
            lifecycle::while_frozen(vm, copy_base, copy_overlay)?;
        } else {
            copy_base()?;
            copy_overlay()?;
        }
        base::mark_format(staged).map_err(Into::into)
    })
}
```

VM が起動中（`running == true`）のとき、`lifecycle::while_frozen(vm, copy_base, copy_overlay)` が呼ばれます。

```rust
// src/lifecycle/mod.rs
pub fn while_frozen(
    vm: &LockedVm,
    meanwhile: impl FnOnce() -> Result<()>,
    copy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let console = vm.console_log();
    let not_frozen = || {
        err(format!(
            "the guest could not freeze its disk; see {}",
            console.display()
        ))
    };
    let mut stream = UnixStream::connect(vm.freeze_socket()).map_err(|_| not_frozen())?;
    meanwhile()?;
    if !sys::receives(&stream, guest::FROZEN, FREEZE_TIMEOUT) {
        return Err(not_frozen());
    }
    let copied = copy();
    let thawed = stream.write_all(guest::THAW).is_ok()
        && sys::receives(&stream, guest::THAWED, FREEZE_TIMEOUT);
    copied?;
    if !thawed {
        return Err(err(format!(
            "the guest did not confirm that its disk was thawed; see {}",
            console.display()
        )));
    }
    Ok(())
}
```

前章で見たゲスト側の凍結リレーのコマンドを思い出してみましょう。

```sh
# guest/omvm-init
relay "VSOCK-LISTEN:$FREEZE_PORT,fork" "SYSTEM:trap true PIPE; fsfreeze -f /mnt || exit; \
echo frozen; read -r _; fsfreeze -u /mnt && echo thawed"
```

ホストとゲストの連携は次のように進みます。

1. ホストが `<VM>/freeze.sock` に接続します。するとゲスト側で `fsfreeze -f /mnt`（`overlay.img` の凍結と dirty page の書き出し）が始まります。
2. ゲストがディスクを凍結している最中に、ホスト側は並行して `meanwhile()`（すなわち `base::copy`：`root/` のクローンと `base.img` のハードリンク作成）を済ませてしまいます。`root/` と `base.img` は読み取り専用で変化しないため、凍結完了を待つ必要がなく、しかも凍結時間を延ばさないように `frozen\n` を受け取る前に実行しています。
3. ホストがソケットから `"frozen\n"` を受け取ったら、ゲストの `overlay.img` が完全に静止したことが確定します。ここで `copy()`（`vm::copy_overlay`：`overlay.img` と `provisioned` のクローン）を実行します。APFS などの CoW クローンなら、この凍結中の処理はわずか約 3 ミリ秒で終わります。
4. ホストが改行 `"\n"`（`guest::THAW`）を送り、ゲストの `read -r _` が終了して `fsfreeze -u /mnt` で解凍され、ホストが `"thawed\n"` を受け取って完了します。

もし手順 3 の最中にホストの `omvm` プロセスが `SIGKILL` 等で突然死したら、ゲストのファイルシステムは凍結されたまま固まってしまうでしょうか。いいえ、心配ありません。ホストのプロセスが死ぬと OS がソケットを閉じるため、ゲスト側の `read -r _` が即座に EOF（終了）を検知して次の文へ進み、必ず `fsfreeze -u /mnt` が実行されて解凍されます。このフェイルセーフなプロトコル設計により、どんな異常時にもゲストがフリーズしたまま放置されることはありません。
