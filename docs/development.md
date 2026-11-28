# Development

English | [日本語](ja/development.md)

## Build and checks

```sh
cargo build
cargo clippy --all-targets
cargo test
```

The minimum supported Rust version is `rust-version` in `Cargo.toml`. Check it with `cargo +<version> clippy --all-targets`.

## E2E tests

Requires Bash, Git, and Python 3.

```sh
cargo build --release
OMVM_BIN=$PWD/target/release/omvm tests/e2e.sh [group...]
```

Without a group, all groups except `docker` run. A step that takes more than 5 minutes fails; the test VMs are deleted and the run ends.

| Group | Covers |
| --- | --- |
| `base` | Building the base with `omvm init` (uses the external network) |
| `ssh` | SSH, agent forwarding, `cp`, `url` |
| `net` | Port mapping, `forward` |
| `docker` | Docker Compose (uses the external network without `OMVM_E2E_IMAGE`) |
| `image` | Images, the `default` image |
| `update` | Changing resources and ports |
| `scripts` | `run`, host actions (uses the external network without `OMVM_E2E_IMAGE`) |
| `lifecycle` | `init.sh`, hooks, deleting broken VMs, rescue |

| Environment variable | Purpose |
| --- | --- |
| `OMVM_E2E_DYLD_LIBRARY_PATH` | Library search path on macOS |
| `OMVM_E2E_HTTP_PORT`, `OMVM_E2E_MOVED_HTTP_PORT` | Set ports without using Python 3 |
| `OMVM_E2E_BASE` | Clone this directory (for example, `~/.local/share/omvm/.base`) instead of building the base. Do not use it when running the `base` group |
| `OMVM_E2E_IMAGE` | Create the shared VM from this image (for example, `~/.local/share/omvm/.images/e2e-tools`). If it contains Docker, `busybox-static`, and Git, `docker` and `scripts` download nothing |

Create the image for `OMVM_E2E_IMAGE` as follows.

```sh
export OMVM_CONFIG_DIR=$(mktemp -d)
cp -R config/scripts "$OMVM_CONFIG_DIR/"
echo 'sudo apt-get update && sudo apt-get install -y --no-install-recommends busybox-static git' >"$OMVM_CONFIG_DIR/init.sh"
omvm create e2e-tools --no-image --mem 1536M --disk 1 --overlay 2
omvm run e2e-tools docker
omvm image create e2e-tools e2e-tools
omvm delete e2e-tools -f
```

From macOS, you can run the Linux (passt) E2E tests inside a `--nested` VM. `tests/setup-linux.sh` installs libkrun and the other tools, and builds `omvm` from source.

```sh
omvm create linux --nested
git archive -o /tmp/omvm.tar --prefix=omvm/ HEAD
omvm cp /tmp/omvm.tar linux:/home/ubuntu/omvm.tar
echo 'tar xf omvm.tar' | omvm ssh linux
echo 'sh omvm/tests/setup-linux.sh' | omvm ssh linux
echo 'cd omvm && OMVM_BIN=$PWD/target/release/omvm tests/e2e.sh' | omvm ssh linux
```

## Policies

- Until 1.0, migration from existing VMs or older versions is not supported.
- Bump `FORMAT` in `src/main.rs` when the files in the state directory change incompatibly.
- Keep `omvm __proxy STATE CONFIG NAME`, the stop request over `ctl.sock`, and the PID on the first line of `lease` unchanged. Stopped VMs keep the `ssh_config` of the release that started them, and running VMs keep their worker and guest bootstrap.
- `config/` is an example. `omvm` provides no extra functions or environment variables for scripts to rely on.
- The English docs are primary. When you change them, update the Japanese translations (`README.ja.md`, `docs/ja/`) too.
