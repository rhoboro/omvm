# Development

English | [日本語](ja/development.md)

## Build and checks

```sh
cargo build
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace
sh tests/guest_action.sh
sh tests/guest_resolv.sh
```

`tests/guest_action.sh` checks the guest's host action client with a stub `socat`, and `tests/guest_resolv.sh` how `omvm-init` keeps the guest's `resolv.conf`. `cargo test --workspace` runs the Rust unit and integration tests; `tests/stopped_vm.rs` runs `omvm` on VMs that never boot.

The minimum supported Rust version is `rust-version` in `Cargo.toml`. Check it with `cargo +<version> clippy --workspace --all-targets`.

## E2E tests

They cover only what needs a running VM. Test everything else with the checks above.

Requires Bash, Git, and Python 3.

```sh
cargo build --release
OMVM_BIN=$PWD/target/release/omvm tests/e2e.sh [group...]
```

Without a group, all groups except `docker` run. A step that takes more than 5 minutes fails; the test VMs are deleted and the run ends.

| Group | Covers |
| --- | --- |
| `base` | Building the base with `omvm init` (uses the external network) |
| `ssh` | SSH, agent forwarding, `exec`, `stats`, `cp`, `url` |
| `net` | TCP and UDP port mapping, including ranges, `forward` |
| `network` | Private networks: names, TCP and UDP between VMs, updates to running guests |
| `docker` | Docker Compose (uses the external network without `OMVM_E2E_IMAGE`) |
| `image` | Images, the `default` image |
| `transfer` | `export`, `import` |
| `update` | Changing resources and ports |
| `scripts` | `run`, host actions (uses the external network without `OMVM_E2E_IMAGE`) |
| `lifecycle` | `init.sh`, hooks, deleting broken VMs, rescue |
| `actions` | Host action cancellation, timeouts, and cleanup after VM exit |

| Environment variable | Purpose |
| --- | --- |
| `OMVM_E2E_DYLD_LIBRARY_PATH` | Library search path on macOS |
| `OMVM_E2E_HTTP_PORT`, `OMVM_E2E_MOVED_HTTP_PORT` | Set ports without using Python 3 |
| `OMVM_E2E_BASE` | Clone this directory (for example, `~/.local/share/omvm/.base`) instead of building the base. Do not use it when running the `base` group |
| `OMVM_E2E_SAVE_BASE` | Copy the base that the `base` group builds to this new directory, for `OMVM_E2E_BASE` in later runs |
| `OMVM_E2E_IMAGE` | Create the shared VM from this image (for example, `~/.local/share/omvm/.images/e2e-tools`). If it contains Docker, `busybox-static`, and Git, `docker` and `scripts` download nothing |

Create the image for `OMVM_E2E_IMAGE` as follows.

```sh
tests/image.sh
```

From macOS, you can run the Linux E2E tests inside a `--nested` VM. `tests/setup-linux.sh` installs libkrun and the other tools, and builds `omvm` from source.

```sh
omvm create linux --nested
git archive -o /tmp/omvm.tar --prefix=omvm/ HEAD
omvm cp /tmp/omvm.tar linux:/home/ubuntu/omvm.tar
echo 'tar xf omvm.tar' | omvm ssh linux
echo 'sh omvm/tests/setup-linux.sh' | omvm ssh linux
echo 'cd omvm && PATH="$HOME/.local/bin:$PATH" OMVM_BIN=$PWD/target/release/omvm tests/e2e.sh' | omvm ssh linux
```

## Benchmarks

Requires Python 3. Times each command in a scratch state directory and prints the median, minimum, and maximum in ms, daily commands first. They run on a VM as in [usage](usage.md): created from an image with Docker, with `--ssh-agent`, `--actions`, and a forwarded port, and reached with `omvm ssh` and `omvm exec`, which also calls a host action. A minimal VM without them follows.

```sh
cargo build --release
OMVM_BIN=$PWD/target/release/omvm tests/bench.py [RUNS]
```

`RUNS` defaults to 20. The first run builds a base and an image and keeps them in `/tmp/omvm-bench-UID/` for the next runs. Everything else is removed after each run, and what an interrupted run left before the next. `RUNS` 0 removes the base and the image too.

The figures in [performance.md](performance.md) come from 30 runs. Record adopted and rejected measures there too.

## Policies

- New versions must read the on-disk state written by previous versions. Make additions default to previous behavior. Bump `FORMAT` in `crates/omvm-sansio-model/src/lib.rs` only when compatibility cannot otherwise be preserved; older formats are then refused. Until 1.0, do not implement migration.
- Keep `omvm __proxy STATE CONFIG NAME`, the stop request over `ctl.sock`, the freeze exchange over `freeze.sock`, the `list` and `cancel ID` commands over `actctl.sock`, and the PID on the first line of `lease` unchanged. Stopped VMs keep the `ssh_config` of the release that started them, and running VMs keep their worker and guest bootstrap.
- The scripts in [recipes.md](recipes.md) are examples. `omvm` provides no extra functions or environment variables for scripts to rely on.
- The English docs are primary. When you change them, update the Japanese translations (`README.ja.md`, `docs/ja/`) too.
