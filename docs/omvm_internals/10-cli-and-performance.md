# Chapter 10: CLI Structure, System Utilities, and Performance Engineering — `src/args.rs`, `src/commands.rs`, `src/completion.rs`, `src/sys.rs`, `src/parallel.rs`

English | [日本語](../ja/omvm_internals/10-cli-and-performance.md)

This final chapter covers the user-facing CLI parser and shell completion generator, multi-VM orchestration and bounded parallelism, OS syscall abstractions in `src/sys.rs`, and the performance engineering principles that guide `omvm`.

## 10.1 Zero-Dependency Argument Parsing and Shell Completion (`src/args.rs`, `src/completion.rs`)

### Type-Safe Option Parsing (`src/args.rs`)

`VmFlags::parse` reads the options of both `create` and `update`. Its `Command` argument decides which command-specific options it accepts, such as `--image` or `--remove-port`. `CreateOptions::parse` then fills in the defaults for `create`.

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

- `split_option` supports both space-separated (`--cpu 2`) and inline (`--cpu=2`) long options while checking `let switch = inline.is_none();` so boolean flags reject bogus values like `--nat=foo`.
- `set` rejects contradictory flag pairs (`--nat --no-nat`) while allowing idempotent repeats (`--nat --nat`).
- `CreateOptions::parse` takes an environment lookup closure `env: impl Fn(&str) -> Option<OsString>`. This dependency injection lets unit tests exercise every combination of `OMVM_DEFAULT_CPU`, `OMVM_DEFAULT_MEM`, `OMVM_SSH_AGENT`, and `OMVM_ACTIONS` with pure closures, without mutating process-global environment variables (`std::env::set_var` is `unsafe` in Rust 2024).

### Help and shell completion (`src/usage.rs`, `src/completion.rs`)

`USAGE` defines the help for each command. Completion extracts command and option names from those entries. `value_label` reads the placeholder after an option, such as `COUNT` in `--cpu COUNT`. Argument parsing uses it in missing-value errors, and completion uses it to expect a value. The unlisted alias `--port` behaves as `-p`.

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
    if !option.starts_with('-') {
        return None;
    }
    let mut pairs = USAGE.iter().flat_map(|text| {
        let words = text.split_whitespace();
        words.clone().zip(words.skip(1))
    });
    let (opt, label) = pairs.find(|(opt, label)| {
        option_name(opt) == option && label.starts_with(|c: char| c.is_ascii_uppercase())
    })?;
    let label = label.strip_suffix("...").unwrap_or(label);
    if opt.starts_with('[') {
        return label.strip_suffix(']').or(Some(label));
    }
    Some(label)
}
```

`completion.rs` reads VM, image and network names without creating the state directory or acquiring locks.

## 10.2 Subcommand Orchestration and Bounded Parallelism (`src/commands.rs`, `src/parallel.rs`)

### 1. Up-Front Validation and Partial-Progress Reporting in `update`

`omvm update` applies changes to a stopped VM in three stages: resizing disks, saving `config`, and updating private network memberships. To prevent invalid network names or exhausted subnets from failing after a slow disk resize has already run, `update` validates the entire network change on an in-memory clone before touching disk:

```rust
// src/commands.rs
pub fn update(state: &Path, name: &str, options: &VmFlags) -> Result<()> {
    let vm = LockedVm::load(state, name)?.into_stopped()?;
    let current = vm.config()?;
    // Before anything is saved, so invalid settings or networks change nothing.
    let config = options.updated(&current)?;
    if let Some(nets) = options.networks() {
        // On a copy, which also finds networks without a free address.
        network::set(state, &mut network::load(state)?, name, nets)?;
    }
    let changed = (config != current).then_some(&config);
    let applied = apply_settings(&vm, options, changed)?;
    let vm = vm.into_locked();
    let change = match options.networks() {
        Some(nets) => {
            join(&vm, nets).map_err(|e| with_applied(format!("change networks: {e}"), &applied))?
        }
        None => None,
    };
    display::print_settings(&vm, &config);
    drop(vm);
    match change {
        Some(change) => change.sync(state),
        None if options.networks().is_some() => network::sync::retry(state, name),
        None => Ok(()),
    }
}
```

If an I/O error still occurs mid-way through `apply_settings` (for instance, after `overlay.img` was resized but while `storage.img` is being resized), `with_applied` appends what was already committed, such as `Applied before failure: overlay=40 GiB, VM config`, to the error message so the user knows the exact state left on disk.

### 2. Bounded Work-Stealing with Scoped Threads (`src/parallel.rs`)

Whether preparing five disks and keys in `create`, stopping VMs in `stop --all`, or syncing `/etc/hosts` across running guests, `omvm` uses `parallel::map`—a small work-stealing thread pool built on `std::thread::scope`:

```rust
// src/parallel.rs
/// Runs `run` on each of `items`, up to `limit` at a time, and returns the results in
/// the order of `items`.
pub fn map<T: Sync, R: Send>(items: &[T], limit: usize, run: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = items.len().min(limit);
    if workers <= 1 {
        return items.iter().map(run).collect();
    }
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
    let mut results = thread::scope(|scope| {
        let threads = start_workers(workers - 1, || {
            thread::Builder::new().spawn_scoped(scope, worker)
        });
        // The caller drains the queue even when no thread could start.
        let mut results = worker();
        for thread in threads {
            results.extend(thread.join().expect("parallel worker panicked"));
        }
        results
    });
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}
```

Using `std::thread::scope` lets worker threads borrow stack slices and closures without `'static` bounds or `Arc` allocations, while `next.fetch_add(1, Ordering::Relaxed)` dynamically balances work across up to `limit` threads. The calling thread is one of them, so the work finishes even if no other thread can be started. Sorting by index restores the input order at the end.

### 3. All-or-Nothing Locking and Change Reduction in `delete --all`

Without `-f`, `omvm delete --all` must refuse to delete anything if any VM is running:

```rust
// src/commands.rs
pub fn delete_all(state: &Path, force: bool) -> Result<()> {
    let mut failures = vec![];
    // Hold every lock, so that no VM starts after the check. The name order prevents
    // deadlocks between callers that hold several locks.
    let mut vms = vec![];
    for name in vm::names(state)? {
        match find_to_delete(state, &name, force) {
            Ok(vm) => vms.extend(vm),
            Err(e) if force => failures.push(format!("{name} ({e})")),
            Err(e) => return Err(e),
        }
    }
    if !force {
        let mut running = vec![];
        for vm in &vms {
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
    let released = parallel::map(&vms, parallel_stops(), |vm| release(vm, force));
    let mut change = None;
    for (vm, released) in vms.iter().zip(released) {
        match remove(vm, released, force, &mut change) {
            Ok(()) => println!("{}", vm.name()),
            Err(e) => failures.push(format!("{} ({e})", vm.name())),
        }
    }
    drop(vms);
    finish_delete(state, failed("could not delete", failures), change)
}
```

`delete_all` acquires the lifecycle lock for every VM in sorted name order before checking `vm.running()`, ensuring no VM can start between the check and the deletion. With `-f`, VMs stop in parallel. `remove` saves each network departure before deleting the VM directory. Only the initial and final network settings are kept. With `-f`, it goes on despite errors unless a worker may still be running. Once all locks are released, `finish_delete` syncs the saved changes once, even if a directory could not be removed.

## 10.3 Absorbing Linux and macOS Syscall Differences (`src/sys.rs`)

While both Linux and macOS are POSIX systems, their socket implementations differ in edge cases when peers disconnect. `src/sys.rs` normalizes these behaviors:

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

On Linux, setting `SO_RCVTIMEO` or `SO_SNDTIMEO` on a `UnixStream` whose peer has already closed succeeds, and the subsequent `read` immediately returns `0` (EOF). On macOS, `setsockopt` returns `EINVAL` if the socket is already disconnected. Because the only purpose of the timeout is to bound blocking reads or writes—and a disconnected socket will never block—treating `EINVAL` on macOS as `Ok(())` lets callers set timeouts without race-condition failures. Similarly, `shutdown_write` ignores `ENOTCONN` on macOS when the peer has already closed.

## 10.4 Principles of Performance Engineering in `omvm`

[performance.md](../performance.md) records the benchmark figures alongside every optimization adopted and every experiment rejected. The table below shows what each command spends its time on:

| Operation | Primary Work on the Critical Path |
| --- | --- |
| `omvm list` | One `stat(2)` per disk and buffered table output |
| `omvm stop` (minimal) | Stop request over `ctl.sock` + blocking `flock` release detection |
| `omvm delete -f` | Removing the pruned ~30-entry boot root + waiting for worker exit |
| `ssh NAME.omvm` | OpenSSH client + guest `sshd` key exchange |
| `omvm image create` (running) | Guest `fsfreeze` (dirty page flush) + APFS `clonefile` |
| `omvm start` (minimal) | Kernel init + parallel disk mounts & IP setup + `sshd` start |
| `omvm create --no-image` | Parallel template clones & keygen + `start` |
| `ssh NAME.omvm` to stopped VM | On-demand `start` via `__proxy` + SSH handshake |

Four engineering principles account for these figures:

1. Pre-compute anything invariant across VMs or boots:
   - Package installation and user creation happen once in `omvm init` (`.base/`).
   - Default-size empty ext4 filesystems are formatted once into `.templates/` and CoW-cloned on `create`.
   - The Alpine boot root is pruned from ~400 entries to ~30 entries at base build time.
   - Worker binaries are linked per binary identity in `.bin/<dev>-<ino>-<mtime>/omvm` rather than per VM, keeping macOS's code-signing verification cache warm.
2. Overlap independent waits on the critical path:
   - `omvm create` runs client keygen, host keygen, `storage.img` cloning, `overlay.img` cloning, and `base` copying in parallel threads.
   - `vmm::run` spawns `omvm __nat` before calling `dlopen` on `libkrun` so port binding overlaps with VM setup.
   - `guest/omvm-init` overlaps all three ext4 disk mounts with `/dev` and static IP setup.
   - `lifecycle::while_frozen` copies `root/` and hard-links `base.img` while waiting for the guest to flush and freeze `overlay.img`.
3. Eliminate unnecessary process spawns (`fork`/`exec`) and syscalls:
   - Query `SSH_AUTH_SOCK` directly in Rust instead of spawning `ssh-add -L`.
   - `exec` into `ssh` and `scp` with `SHELL=/bin/sh`.
   - Stage `/run`, `/tmp`, keys, and `sshd_config` using BusyBox and shell built-ins (`printf`, `read`) before `pivot_root`, avoiding the first-exec cost of Ubuntu's 10 MB `uutils` `coreutils` binary.
   - Skip `/omvm-init services` on minimal VMs and `exec /usr/sbin/sshd` directly from `pivot_root`.
   - Scan `/proc/[0-9]*` using shell tests `[ -ef ]` and unmount all bootstrap mounts in a single `umount` call.
4. Measure rigorously and reject complexity that does not pay for itself:
   - The "Experiments not adopted" table in `docs/performance.md` documents experiments that were benchmarked and rejected—such as OpenSSH `ControlMaster`/`ControlPersist` (which saved ~25 ms on subsequent SSH calls at the cost of leaving background proxy processes and control sockets alive per VM) or unbounded parallel `stop --all` (which, with 8 VMs in nested KVM, was more than twice as slow as serial stops due to host CPU contention, leading to the `cpus / 2` bound in `parallel_stops()`).

---

This concludes our tour of One More VM (`omvm`). Across the Rust workspace and the guest bootstrap scripts, every module is designed around direct use of operating system primitives, clear ownership boundaries, and measurable simplicity.
