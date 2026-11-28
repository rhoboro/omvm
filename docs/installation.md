# Installing One More VM

English | [日本語](ja/installation.md)

## Platforms

On both Linux and macOS, libkrun 1.19.8 or a later 1.x is supported.

### Linux

```sh
sudo apt install e2fsprogs passt
```

If you lack permission for `/dev/kvm`, run `sudo usermod -aG kvm "$USER"` and log in again.

If no package provides a supported libkrun, build it from the [`v1.19.8` tag](https://github.com/libkrun/libkrun/tree/v1.19.8) with `make BLK=1 NET=1 && sudo make BLK=1 NET=1 install`. Get libkrunfw from its [releases](https://github.com/libkrun/libkrunfw/releases/latest).

### macOS

```sh
brew install rhoboro/tap/omvm
```

The formula builds `omvm` from source and installs its dependencies. To build it yourself instead, install the dependencies with `brew install libkrun libkrunfw e2fsprogs libslirp` and follow [Build](#build).

## Build

```sh
git clone https://github.com/rhoboro/omvm.git
cd omvm
cargo install --locked --path .
```

On macOS, `cargo build` and `cargo install` sign the binary with the Hypervisor entitlement automatically (see `.cargo/config.toml` and `scripts/link-sign.sh`). Cargo reads that config from the current directory, so `cargo install --git` builds an unsigned binary.

## Environment variables

- `OMVM_HOME`: the state directory. Defaults to `~/.local/share/omvm`.
- `OMVM_CONFIG_DIR`: the config directory (`init.sh`, `scripts/`, `actions/`). Defaults to `~/.config/omvm`. A VM started by `ProxyCommand` uses the config directory from the last time `omvm` started it.
- `OMVM_SSH_AGENT`: `1` makes `create` behave as if `--ssh-agent` were given (`0`, empty, or unset disables it). `--no-ssh-agent` takes precedence.
- `OMVM_ACTIONS`: `1` makes `create` behave as if `--actions` were given. `--no-actions` takes precedence.
- `OMVM_DEFAULT_CPU`, `OMVM_DEFAULT_MEM`: the `create` defaults for `--cpu` and `--mem`.

## SSH authentication

`create` generates a client key for each VM (`<VM name>/id_ed25519`) and registers the public key in the guest. `omvm` and the generated `ssh_config` log in as the `ubuntu` user with this key and do not use the host's SSH agent. `ubuntu` can use `sudo` without a password.

A VM created with `omvm create myvm --ssh-agent` signs with the host's SSH agent inside the guest. Any guest process can request signatures from every key in the agent, so enable it only for VMs you trust. `create` fails if the agent holds no keys. The guest's `/run/ssh-agent.sock` connects to the host's `SSH_AUTH_SOCK`, and SSH sessions (`ssh`, `run`, external clients) get it as `SSH_AUTH_SOCK`. Restart the VM when the host socket changes.

The setting is saved per VM and applies to later `omvm start myvm` commands. `omvm ssh myvm` works without the agent, but accessing Git repositories over SSH then needs separate authentication.

## Creating and updating VMs

`create` defaults to 1 vCPU, 1 GiB of memory, a 10 GiB `--disk` (`/storage`, for Docker), and a 20 GiB `--overlay` (the writable layer of the root filesystem, including `~/app`). `-p HOST:GUEST` forwards a TCP port on `127.0.0.1`. SSH goes over vsock and needs no port.

`--nested` gives the guest nested virtualization (`/dev/kvm`) and saves the setting. It requires Apple M3 or later with macOS 15 or later, or Linux with nested KVM enabled.

Without an image, `create` builds the VM from the Ubuntu base and runs `init.sh`. The base is built automatically when needed. `omvm init` builds it ahead of time or rebuilds it with current packages (requires network access). `create` prints the versions of the base it uses. Rebuilding the base does not affect existing VMs or images.

`update` changes only the given settings of a stopped VM. `--remove-port` is applied before `-p`. Disks are changed on a copy, which needs temporary free space.

To save disk space, the guest changes some apt defaults in `/etc/apt/apt.conf.d/90omvm`: package lists are stored compressed, the cache is built in memory, downloaded `.deb` files are not kept, and connections time out. Edit that file in the VM, or override it with a later file such as `99local`.

## OAuth localhost callbacks

1. Start the CLI login in the VM and leave it waiting for the callback. Find the port in the `redirect_uri` of the authorization URL. If the URL does not show it, find the port the CLI listens on with `netstat -lntp` in the guest.
2. In another host terminal, forward that port, for example `omvm forward myvm 49152`. The command stays in the foreground while forwarding.
3. Open the authorization URL shown by the CLI, unchanged, in a browser on the host. After logging in, press Ctrl+C in the forwarding terminal.

`forward` temporarily forwards the host's `127.0.0.1` to the same TCP port on the guest's `127.0.0.1` over the existing SSH path. It needs no VM restart or `-p` setting. It does not detect ports, and fails if the port is in use on the host. Tools that listen only on IPv6 `::1` are not supported. Open the browser on the host running `omvm forward`.

If `omvm` runs on a remote host, also add SSH forwarding on the machine with the browser. For example, run `omvm forward myvm 49152` remotely, then run `ssh -N -L 127.0.0.1:49152:127.0.0.1:49152 user@omvm-host` locally.

## Guest scripts

Guest scripts are shell scripts in the config directory that run as the guest's `ubuntu` user, with `set -eu`, in `/home/ubuntu`. The host sends them on every run, so changes also apply to existing VMs.

### `run`

`run NAME SCRIPT [ARG...]` runs `~/.config/omvm/scripts/SCRIPT.sh`. `ARG`s become the script's positional parameters.

```bash
# ~/.config/omvm/scripts/web.sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends neovim ripgrep
cd ~/app && ~/.local/bin/mise install
```

If SSH disconnects during `run`, give the VM at least `--mem 3G`.

### `init.sh`

`~/.config/omvm/init.sh` is a special guest script that runs automatically, once, on a new VM's first boot. If it fails, `omvm start` runs it again. VMs created from an image do not run it, because the image records that it has run. Put settings such as your Git user here.

### Examples

The repository's `config/` has examples (`init.sh` and `scripts/clone.sh`, `mise.sh`, `rust.sh`, `docker.sh`). Copy the ones you use to `~/.config/omvm/`.

```sh
mkdir -p ~/.config/omvm/scripts
cp config/scripts/docker.sh ~/.config/omvm/scripts/
```

### Start and stop hooks

Guest scripts can register hooks that run on every guest start and stop. Executables in `/etc/omvm/start.d/` run in the background on each start (output and failures go to `console.log`), and executables in `/etc/omvm/stop.d/` run on each `stop`. `docker.sh` registers both, and `start` returns without waiting for the daemons. If a `docker` command fails right after start, wait a few seconds. The logs are `/tmp/dockerd.log` and `/tmp/containerd.log`.

## Host actions

In a VM created with `omvm create myvm --actions`, the guest can run the host's `~/.config/omvm/actions/NAME` as the command `NAME`. This lets you use tools such as the host's `gh` without putting credentials in the guest.

A host action is an executable file with a shebang.

```sh
#!/bin/sh
# ~/.config/omvm/actions/pr (on the host, chmod +x)
repo=$(printf '%s\n' "$OMVM_GIT_REMOTE_URL" | sed -E 's#^(git@|https://)github.com[:/]##; s#\.git$##')
exec gh pr create --repo "$repo" --head "$OMVM_GIT_BRANCH" "$@"
```

```sh
# guest
pr --title 'Fix typo' --body-file - < body.md
```

The script runs as the host user with `$HOME` as the working directory. Arguments and standard input (unless it is a terminal) come from the guest. The script starts after standard input has been read to the end. Arguments and standard input are limited to 1 MiB combined. Standard output and standard error appear together on the guest's standard output. The exit code is not returned. Each VM can run up to 4 host actions at once.

The following variables are added to the worker's environment. `OMVM_GIT_*` are set only inside a Git repository.

| Variable | Value |
| --- | --- |
| `OMVM_VM` | VM name |
| `OMVM_PWD`, `OMVM_UID`, `OMVM_GID` | Caller's working directory, UID, and GID |
| `OMVM_GIT_ROOT` | Repository root |
| `OMVM_GIT_BRANCH`, `OMVM_GIT_HEAD` | Current branch name and HEAD commit ID |
| `OMVM_GIT_REMOTE`, `OMVM_GIT_REMOTE_URL` | Name and URL of the current branch's upstream remote, or `origin` if there is none |

The commands are created in `/run/omvm/bin` when the VM starts, and the directory is appended to `PATH`. Use `omvm-action NAME [ARG...]` for a host action that shares its name with a guest command or was added after start.

Any guest process can call host actions and can forge `OMVM_*`.

## Zed and external SSH clients

`omvm url` prints `ssh://<VM name>.omvm`. In Zed, open it with, for example, `zed "$(omvm url myvm)/home/ubuntu/app"`. Add the line below once, before the first `Host` in `~/.ssh/config`, to also connect with `ssh <VM name>.omvm`. The `ProxyCommand` in `ssh_config` (`omvm __proxy`) relays the connection to the VM's `ssh.sock`, starting the VM if it is stopped. To connect directly over TCP, map a port with, for example, `-p 2222:22` and authenticate with the VM's `id_ed25519`.

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

## Images

`image create` saves a VM as an image, and `create --image IMAGE` builds a new VM on it. Without an explicit choice, the image named `default` is used if it exists. If there is no `default`, or with `--no-image`, the VM is created from the Ubuntu base. Updating `init.sh` or the base does not change saved images. Credentials in `/home/ubuntu` are included in images.

```sh
# Rebuild default with the latest init.sh
omvm create tmp --no-image
omvm image delete default
omvm image create tmp default
omvm delete tmp -f
```

See [Images in filesystem.md](filesystem.md#images) for what is saved.

## State directory

If you change `OMVM_HOME`, update the `Include` path to match. Because SSH uses it, the path must be UTF-8 without newlines, `"`, `\`, `$`, `%`, or `` ` ``. The same applies to the paths of the `omvm` binary and the config directory. Because macOS limits the length of Unix socket paths, `<state directory>/<VM name>/freeze.sock` must be at most 103 bytes. A VM name can be at most 63 characters, and at most "90 minus the byte length of the state directory's real path" characters. For example, `/Users/alice/.local/share/omvm` (30 bytes) allows up to 60 characters.

## Troubleshooting

- If startup fails, check `<state directory>/<VM name>/console.log`.
- If macOS reports `VmSetup(VmCreate)`, check that `codesign -d --entitlements - --xml "$(command -v omvm)"` shows `com.apple.security.hypervisor` and that `sysctl -n kern.hv_support` prints `1`.
- If `create` failed partway, retry with `omvm start <VM name>` or delete the VM with `omvm delete <VM name> -f`.
- `omvm list` shows a VM with a corrupt config as `broken`. Delete it with `omvm delete <VM name> -f`.
- `omvm delete -f` kills a running VM without running `stop.d`.
- If a VM no longer boots, for example because sshd is broken, start it with `omvm start <VM name> --rescue` and repair `/rescue` through `omvm ssh <VM name>` (for example, `sudo chroot /rescue apt-get install --reinstall openssh-server`). Changes to `/` are discarded. Run `omvm stop`, then `start` normally.
- If `omvm stop` does not finish, force it with `omvm stop <VM name> -f`.
- After updating `omvm`, restart running VMs with `omvm stop` and `omvm start`. Until then, `image create` cannot save them.
