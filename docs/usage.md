# Using One More VM

English | [日本語](ja/usage.md)

## Basic usage

[`init.sh`](#initsh) in `~/.config/omvm/` runs once on a new VM.
This example installs Git and sets the user name and email that committing requires.

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends ca-certificates curl git

# GitHub's published host key, not an unauthenticated ssh-keyscan at boot.
install -d -m 0700 ~/.ssh
echo 'github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl' >> ~/.ssh/known_hosts
git config --global user.name 'Your Name'
git config --global user.email you@example.com
```

To connect as `<VM name>.omvm` from Zed and other SSH clients, add the line below once, before the first `Host` in `~/.ssh/config`.

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

### Shell completion

Add `source <(omvm completion bash)` to `~/.bashrc`, or `source <(omvm completion zsh)` to `~/.zshrc` after `compinit`.

Tab completes commands, options, and existing VM, image, and network names. To complete a value for `--image` or `--network`, use a space rather than `=`.

### Create a development VM

`clone`, `docker`, and `main-pr` assume the scripts in [recipes.md](recipes.md).

```bash
# Enable the host's SSH agent and host actions, and forward port 8080
omvm create myvm --ssh-agent --actions -p 8080:8080
# Clone a repository into ~/apps/ (scripts/clone.sh)
omvm run myvm clone org/repo
# Install Docker (scripts/docker.sh)
omvm run myvm docker
# Log in to the VM over SSH
omvm ssh myvm
# Connect from any SSH client
zed "$(omvm url myvm)/home/ubuntu/apps/repo"
```

### From a code change to a pull request

```bash
omvm ssh myvm
~$ cd ~/apps/repo
~$ git switch -c fix-typo
~$ git commit -am 'Fix typo'
# Push, signing with the host's SSH agent
~$ git push -u origin fix-typo
# Open a pull request to main with the host's gh command (actions/main-pr)
~$ main-pr --title 'Fix typo' --body 'Fix a typo in the README.'
```

### Create VMs faster from an image

```bash
# Save the VM, with init.sh already run, as the default image
omvm image create myvm default
# Later create commands start from the default image
omvm create myvm2 --ssh-agent --actions -p 8081:8080
```

### Move a VM to another host

```bash
omvm stop myvm
# Send it directly over SSH
omvm export myvm | ssh other-host omvm import myvm

# Or save it to a file, and import it on the other host
omvm export myvm > myvm.tar.gz
omvm import myvm < myvm.tar.gz
```

### Clean up a VM

```bash
omvm stop myvm
omvm delete myvm
```

## Environment variables

- `OMVM_HOME`: the state directory. Defaults to `~/.local/share/omvm`.
- `OMVM_CONFIG_DIR`: the config directory (`init.sh`, `scripts/`, `actions/`). Defaults to `~/.config/omvm`.
- `OMVM_SSH_AGENT`: `1` makes `create` behave as if `--ssh-agent` were given.
- `OMVM_ACTIONS`: `1` makes `create` behave as if `--actions` were given.
- `OMVM_DEFAULT_CPU`, `OMVM_DEFAULT_MEM`: the `create` defaults for `--cpu` and `--mem`.
- `OMVM_NAT_SUBNET`: the IPv4 `/24` network address for NAT. Defaults to `10.0.2.0/24`. It takes effect at VM startup (including the base builder) and is not saved in VM configuration. The guest address ends in `.15`, and the gateway and DNS address in `.2`.

## Commands

Run `omvm --help` for the options.

| Command | Description |
| --- | --- |
| `init` | Builds or rebuilds the Ubuntu base |
| `create NAME` | Creates and starts a VM |
| `start NAME` | Starts a VM |
| `stop (NAME \| --all)` | Stops a VM |
| `update NAME` | Changes the settings of a stopped VM |
| `list` | Lists VMs and their states |
| `stats NAME` | Shows the resource usage of a running VM |
| `ssh NAME` | Connects to a VM over SSH |
| `exec NAME [-i] [-t] [-it] -- COMMAND [ARG...]` | Runs a command in a VM |
| `url NAME` | Prints the SSH URL for Zed and other editors |
| `run NAME SCRIPT [ARG...]` | Runs a guest script |
| `cp SRC DST` | Copies between the host and a VM. The VM side is `NAME:/absolute/path` |
| `forward NAME PORT` | Forwards a port temporarily |
| `action (list NAME \| cancel NAME ID)` | Lists or cancels running host actions |
| `image create NAME IMAGE` | Saves a VM as an image |
| `image list` | Lists images |
| `image delete (IMAGE \| --all)` | Deletes an image |
| `delete (NAME \| --all)` | Deletes a VM. A running VM needs `-f` |
| `export NAME` | Writes a stopped VM to stdout as tar.gz |
| `import NAME` | Creates a VM from tar.gz on stdin, without starting it |
| `network create NAME` | Creates a private network |
| `network list` | Lists networks and their subnets |
| `network inspect NAME` | Shows a network's VMs, addresses, and states |
| `network delete NAME` | Deletes a network without VMs |
| `completion (bash \| zsh)` | Prints the shell completion script |

`omvm stats dev` prints CPU, memory, network, and disk usage every second until you press Ctrl+C. It does not start a stopped VM. `omvm stats dev --interval 2 --count 3` prints three reports two seconds apart.

`ssh`, `exec`, `run`, `cp`, and `forward` all start a stopped VM, but do not run `init.sh`.

`exec` exits with the command's exit status. Use `-i` to pass stdin through and `-t` to allocate a terminal. `-it` needs stdin to be a terminal. Without `-t`, stdout and stderr stay separate.

```sh
omvm exec dev -i -- jq . < foo.json | head
omvm exec dev -it -- vim notes.txt
```

`stop --all` and `delete --all` stop VMs in parallel, up to half the host's CPU count at a time. A VM that fails is reported, and the others are still stopped or deleted. `delete -f` deletes a VM despite errors, unless it cannot tell that the worker has stopped.

`export` includes the disks, settings, and SSH keys, but not the VM's private networks; join them with `omvm update NAME --network NET`. The importing host needs the same CPU architecture; macOS and Linux can be mixed.

## Creating and updating VMs

`create` enables NAT by default. Use `--no-nat` to create a VM without external networking, or `--nat` to enable it explicitly. The setting is saved per VM and shown in the `NAT` column of `omvm list`; change it with `omvm update NAME --nat` or `--no-nat` while the VM is stopped. Use `-p HOST:GUEST` for TCP or `-p HOST:GUEST/udp` for UDP. See [port forwarding](network.md#port-forwarding). Use [`--host-port PORT`](network.md#host-ports) to let the guest reach the host's `127.0.0.1:PORT`. SSH goes over vsock and works either way.

NAT cannot be disabled while the VM has persistent port mappings or host ports. `--no-nat` fails if any remain; combine it with `--remove-port` and `--remove-host-port` options to remove them in the same update. SSH-based forwarding is unchanged. Private networks are independent of NAT.

`create` defaults to 1 vCPU, 1 GiB of memory, a 10 GiB `--disk` (`/storage`, for Docker), and a 20 GiB `--overlay` (the writable layer of the root filesystem, including the home directory).

`--nested` gives the guest nested virtualization (`/dev/kvm`) and saves the setting, which `update` cannot change. It requires Apple M3 or later with macOS 15 or later, or Linux with nested KVM enabled.

Without an image, `create` builds the VM from the Ubuntu base and runs `init.sh`. The base is built automatically when needed. `omvm init` builds it ahead of time or rebuilds it with current packages (requires network access). Rebuilding the base does not affect existing VMs or images.

`update` changes only the given settings of a stopped VM: disks first, then the VM config, then networks. If a step fails, changes already applied are kept and listed in the error.

## Private networks

VMs on the same network reach each other by name over IPv4. A VM can be on several networks.

```bash
omvm network create net1
omvm create db --network net1
omvm create web --network net1
omvm ssh web
~$ psql -h db.omvm
```

`network create` picks the first free `/24` in `172.16.0.0/12`. Choose another range with `--subnet CIDR`, for example when the automatic one overlaps a LAN or VPN. Subnets must be private and must not overlap the NAT or each other.

Each VM gets a fixed address on each of its networks. In the guest, `/etc/hosts` names the VMs it shares a network with:

| Name | Address |
| --- | --- |
| `<VM>.<network>.omvm` | The VM's address on that network |
| `<VM>.omvm` | The same, when the two VMs share only one network |

`omvm update NAME --network NET...` replaces the networks of a stopped VM, keeping its addresses on the networks it stays on. `--no-network` removes it from all of them. When a VM is created, changed, or deleted, the running VMs that share a network with it get the new names before the command returns. Stopped VMs get them when they start. If a guest cannot be updated, the command names it and exits with an error; the change itself is saved. Repeating `update` with the same network options retries the synchronization. VMs on networks need names that are valid host names: ASCII letters, digits, and `-`, not at the end.

The guest's sshd does not listen on these networks. See [network.md](network.md#private-networks) for how frames travel.

## SSH authentication

`create` generates an SSH key for each VM and sets up login as the `ubuntu` user. `ubuntu` can use `sudo` without a password.

A VM with `--ssh-agent` signs with the host's SSH agent (`SSH_AUTH_SOCK`) inside the guest. Any guest process can list the agent's keys and request signatures from every one of them. Other requests, such as adding or removing keys, are refused.

The setting is saved per VM and shown in the `SSH-AGENT` column of `omvm list`. Change it with `omvm update myvm --ssh-agent` or `--no-ssh-agent`. With the setting on, starting the VM, except with `--rescue`, fails if `ssh-add -L` lists no keys.

## Zed and external SSH clients

`omvm url` prints `ssh://<VM name>.omvm`. In Zed, open it with, for example, `zed "$(omvm url myvm)/home/ubuntu/apps/repo"`. You can also connect with `ssh <VM name>.omvm`. Both need the `Include` from [Basic usage](#basic-usage). A stopped VM starts when you connect. On macOS, a VM started this way stops when you quit the app that connected, such as Zed, unless the app is turned on under App Background Activity in System Settings > General > Login Items & Extensions. A VM started with `omvm start` keeps running.

## Guest scripts

Guest scripts are shell scripts in the config directory that run as the guest's `ubuntu` user, with `set -eu`, in `/home/ubuntu`. The host sends them on every run, so changes also apply to existing VMs.

### `run`

`run NAME SCRIPT [ARG...]` runs `~/.config/omvm/scripts/SCRIPT.sh`. `ARG`s become the script's positional parameters.

```bash
# ~/.config/omvm/scripts/web.sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends neovim ripgrep
```

### `init.sh`

`~/.config/omvm/init.sh` is a special guest script that runs automatically, once, on a new VM's first boot. If it fails, `omvm start` runs it again. VMs created from an image do not run it, because the image records that it has run.

### Start and stop hooks

Executables in `/etc/omvm/start.d/` run each time the VM starts, and those in `/etc/omvm/stop.d/` each time it stops. [`docker.sh`](recipes.md#install-docker) registers hooks there to start and stop the Docker daemons.

## Host actions

In a VM created with `omvm create myvm --actions`, the guest can run the host's `~/.config/omvm/actions/NAME` as the command `NAME`. A host action is an executable file with a shebang.

The saved setting appears in the `ACTIONS` column of `omvm list`. While the VM is stopped, change it with `omvm update myvm --actions` or `--no-actions`. A rescue boot disables host actions without changing the saved setting.

For example, [`main-pr`](recipes.md#open-a-pull-request-to-main-from-the-guest) opens a pull request from the guest's current branch to main. `gh` is hard to restrict to fine-grained permissions, but a host action exposes only the operations you allow the guest.

```sh
# In the guest
main-pr --title 'Fix typo' --body-file - < body.md
```

The script runs as the host user with `$HOME` as the working directory, in the environment of the command that started the VM, such as `omvm start` or an SSH client like Zed. `PATH` is the exception: on the first action after the VM starts, omvm runs the host user's login shell with `-lic` in `$HOME` and uses its `PATH`, followed by directories found only in the inherited one. If the shell fails or runs longer than three seconds, the inherited `PATH` is used. Either result applies until the VM stops.

Arguments and standard input come from the guest, and the output appears in the guest. Unless standard input is a terminal, the guest command reads it to the end before sending the request; give it `</dev/null` where standard input stays open, as in a background job or a tool that keeps a pipe open. On normal completion, the guest command returns the main script's exit status. If the host refuses the request, the guest command exits with 255.

From the host, `omvm action list NAME` shows the running actions for VM `NAME`, one row per action with its ID and action name. `omvm action cancel NAME ID` submits a cancellation request for that action. It returns once the request is accepted, without waiting for the action to exit. Up to four actions can run at once per VM; further execution requests are refused until a slot opens, but listing and cancellation still work.

Pressing Ctrl-C in the guest cancels a running action and exits with 130. Cancellation from the host also reports 130 unless the action has already exited. Actions have no deadline by default. Set `--action-timeout SECONDS` on `omvm create` or `omvm update` while the VM is stopped to save a deadline for that VM. An action that times out reports 124. Set the timeout to `0` to disable it.

Actions run in their own process groups. When the main script exits normally, processes still in its group are killed immediately without changing its exit status. Cancellation, timeout, or VM exit sends `SIGTERM` to the group, then `SIGKILL` after about 250 ms. `omvm stop` and `omvm delete` do not wait for action cleanup. Neither `&` nor `nohup` moves a process out of the group. To run a daemon that survives even VM deletion, start it in a new session and detach its standard streams. For an example that starts a process in a new session, see [recipes.md](recipes.md#stop-the-vm-from-the-guest).

The following variables are set in the script's environment. `OMVM_GIT_*` are set only inside a Git repository.

| Variable | Value |
| --- | --- |
| `OMVM_VM` | VM name |
| `OMVM_PWD`, `OMVM_UID`, `OMVM_GID` | Caller's working directory, UID, and GID |
| `OMVM_GIT_ROOT` | Repository root |
| `OMVM_GIT_BRANCH`, `OMVM_GIT_HEAD` | Current branch name and HEAD commit ID |
| `OMVM_GIT_REMOTE`, `OMVM_GIT_REMOTE_URL` | Name and URL of the current branch's upstream remote, or `origin` if there is none |

Write the arguments on the second line as `# Usage: ARG...` and a summary on the third line as `# SUMMARY`. `omvm-action` without arguments lists them with each host action's name.

```sh
#!/bin/sh
# Usage: --title TITLE (--body BODY | --body-file -) [--draft]
# Opens a PR from the current branch to main.
```

```sh
# In the guest
$ omvm-action
gopen
    Opens the current repository on GitHub.
main-pr --title TITLE (--body BODY | --body-file -) [--draft]
    Opens a PR from the current branch to main.
```

The host action commands and the list are created when the VM starts. Use `omvm-action NAME [ARG...]` for a host action that shares its name with a guest command or was added after start.

Any guest process can call host actions and set the `OMVM_*` values other than `OMVM_VM`.

## Images

`image create` saves a VM as an image, and `create --image IMAGE` builds a new VM on it. Without an explicit choice, the image named `default` is used if it exists. If there is no `default`, or with `--no-image`, the VM is created from the Ubuntu base. Updating `init.sh` or the base does not change saved images.

With an image, `create --overlay` resizes the copied overlay. If resizing fails, no VM is created.

See [Images in filesystem.md](filesystem.md#images) for what is saved.

## OAuth localhost callbacks

1. Start the CLI login in the VM and leave it waiting for the callback. Find the port in the `redirect_uri` of the authorization URL.
2. In another host terminal, forward that port, for example `omvm forward myvm 49152`. The command stays in the foreground while forwarding.
3. Open the authorization URL shown by the CLI, unchanged, in a browser on the host. After logging in, press Ctrl-C in the forwarding terminal.

`forward` temporarily forwards the host's `127.0.0.1` to the same port in the guest. It needs no VM restart or `-p` setting.

For a script that does this for Claude Code, see [recipes.md](recipes.md#use-the-hosts-browser-to-log-in-to-claude-code-in-a-vm).

## Troubleshooting

- Startup reports worker errors on stderr. For the full boot log, see `<state directory>/<VM name>/console.log`.
- If macOS reports `VmSetup(VmCreate)`, check that `codesign -d --entitlements - --xml "$(command -v omvm)"` shows `com.apple.security.hypervisor` and that `sysctl -n kern.hv_support` prints `1`.
- If `create` failed partway, retry with `omvm start <VM name>` or delete the VM with `omvm delete <VM name> -f`.
- `omvm list` shows a VM with a corrupt config as `broken`. Delete it with `omvm delete <VM name> -f`.
- If a VM no longer boots, for example because sshd is broken, start it with `omvm start <VM name> --rescue` and repair `/rescue` through `omvm ssh <VM name>` (for example, `sudo chroot /rescue apt-get install --reinstall openssh-server`). Changes to `/` are discarded, and the SSH agent, host actions, and private networks are not available. Run `omvm stop`, then `start` normally.
- If SSH disconnects during `run`, the VM may be out of memory. Add memory with, for example, `omvm update myvm --mem 3G`.
- If `omvm stop` does not finish, force it with `omvm stop <VM name> -f`.
- After upgrading `omvm`, running VMs keep the release that started them until `omvm stop` and `omvm start`.
