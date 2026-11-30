# Using One More VM

English | [日本語](ja/usage.md)

## Basic usage

These examples assume the samples in [config/](../config/README.md) are in `~/.config/omvm/`.

Committing requires a Git user name and email, so set them in [`init.sh`](../config/init.sh).

To connect as `<VM name>.omvm` from Zed and other SSH clients, add the line below once, before the first `Host` in `~/.ssh/config`.

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

### Create a development VM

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

### Clean up a VM

```bash
omvm stop myvm
omvm delete myvm
```

## Environment variables

- `OMVM_HOME`: the state directory. Defaults to `~/.local/share/omvm`. Its contents are not meant to be edited by hand.
- `OMVM_CONFIG_DIR`: the config directory (`init.sh`, `scripts/`, `actions/`). Defaults to `~/.config/omvm`.
- `OMVM_SSH_AGENT`: `1` makes `create` behave as if `--ssh-agent` were given.
- `OMVM_ACTIONS`: `1` makes `create` behave as if `--actions` were given.
- `OMVM_DEFAULT_CPU`, `OMVM_DEFAULT_MEM`: the `create` defaults for `--cpu` and `--mem`.

If you change `OMVM_HOME`, update the path of the [`Include` in `~/.ssh/config`](#basic-usage) to match.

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
| `ssh NAME` | Connects to a VM over SSH |
| `url NAME` | Prints the SSH URL for Zed and other editors |
| `run NAME SCRIPT [ARG...]` | Runs a guest script |
| `cp SRC DST` | Copies between the host and a VM. The VM side is `NAME:/absolute/path` |
| `forward NAME PORT` | Forwards a port temporarily |
| `image create NAME IMAGE` | Saves a VM as an image |
| `image list` | Lists images |
| `image delete (IMAGE \| --all)` | Deletes an image |
| `delete (NAME \| --all)` | Deletes a VM. A running VM needs `-f` |

`ssh`, `run`, `cp`, and `forward` all start a stopped VM, but do not run `init.sh`.

## Creating and updating VMs

`create` defaults to 1 vCPU, 1 GiB of memory, a 10 GiB `--disk` (`/storage`, for Docker), and a 20 GiB `--overlay` (the writable layer of the root filesystem, including the home directory). `-p HOST:GUEST` forwards a TCP port on `127.0.0.1`. SSH goes over vsock and needs no port.

`--nested` gives the guest nested virtualization (`/dev/kvm`) and saves the setting. It requires Apple M3 or later with macOS 15 or later, or Linux with nested KVM enabled.

Without an image, `create` builds the VM from the Ubuntu base and runs `init.sh`. The base is built automatically when needed. `omvm init` builds it ahead of time or rebuilds it with current packages (requires network access). Rebuilding the base does not affect existing VMs or images.

`update` changes only the given settings of a stopped VM.

## SSH authentication

`create` generates an SSH key for each VM and sets up login as the `ubuntu` user. `ubuntu` can use `sudo` without a password.

A VM with `--ssh-agent` signs with the host's SSH agent (`SSH_AUTH_SOCK`) inside the guest. Any guest process can request signatures from every key in the agent, so enable it only for VMs you trust.

The setting is saved per VM and shown in the `SSH-AGENT` column of `omvm list`. Change it with `omvm update myvm --ssh-agent` or `--no-ssh-agent`. With the setting on, `create` and `start` (except with `--rescue`) fail if `ssh-add -L` lists no keys.

## Zed and external SSH clients

`omvm url` prints `ssh://<VM name>.omvm`. In Zed, open it with, for example, `zed "$(omvm url myvm)/home/ubuntu/apps/repo"`. You can also connect with `ssh <VM name>.omvm`. Both need the `Include` from [Basic usage](#basic-usage). A stopped VM starts when you connect.

## Guest scripts

Guest scripts are shell scripts in the config directory that run as the guest's `ubuntu` user, with `set -eu`, in `/home/ubuntu`. The host sends them on every run, so changes also apply to existing VMs.

### `run`

`run NAME SCRIPT [ARG...]` runs `~/.config/omvm/scripts/SCRIPT.sh`. `ARG`s become the script's positional parameters.

```bash
# ~/.config/omvm/scripts/web.sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends neovim ripgrep
cd ~/apps/repo && ~/.local/bin/mise install
```

### `init.sh`

`~/.config/omvm/init.sh` is a special guest script that runs automatically, once, on a new VM's first boot. If it fails, `omvm start` runs it again. VMs created from an image do not run it, because the image records that it has run.

### Start and stop hooks

Executables in `/etc/omvm/start.d/` run each time the VM starts, and those in `/etc/omvm/stop.d/` each time it stops. `docker.sh` registers hooks there to start and stop the Docker daemons.

## Host actions

In a VM created with `omvm create myvm --actions`, the guest can run the host's `~/.config/omvm/actions/NAME` as the command `NAME`. A host action is an executable file with a shebang.

For example, [config/actions/main-pr](../config/actions/main-pr) opens a pull request from the guest's current branch to main. `gh` is hard to restrict to fine-grained permissions, but a host action exposes only the operations you allow the guest.

```sh
# guest
main-pr --title 'Fix typo' --body-file - < body.md
```

The script runs as the host user with `$HOME` as the working directory, in the environment of the command that started the VM, such as `omvm start` or an SSH client like Zed. Arguments and standard input come from the guest, and the output appears in the guest. Unless standard input is a terminal, the guest command reads it to the end before sending the request; give it `</dev/null` where standard input stays open, as in a background job or a tool that keeps a pipe open. The exit code becomes the guest command's; it is 255 if the host refuses the request. Interrupting the guest command does not stop the script. Up to 4 scripts run at once; further requests are refused until one ends.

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
# Usage: --title TITLE --body BODY
# Opens a PR from the current branch to main.
```

```sh
# guest
$ omvm-action
gopen
    Opens the current repository on GitHub.
main-pr --title TITLE (--body BODY | --body-file -) [--draft]
    Opens a PR from the current branch to main.
```

The host action commands and the list are created when the VM starts. Use `omvm-action NAME [ARG...]` for a host action that shares its name with a guest command or was added after start.

Any guest process can call host actions. Do not trust the `OMVM_*` values unconditionally.

## Images

`image create` saves a VM as an image, and `create --image IMAGE` builds a new VM on it. Without an explicit choice, the image named `default` is used if it exists. If there is no `default`, or with `--no-image`, the VM is created from the Ubuntu base. Updating `init.sh` or the base does not change saved images. Credentials in `/home/ubuntu` are included in images.

With an image, `create --overlay` resizes the copied overlay. If resizing fails, no VM is created.

```sh
# Rebuild default with the latest init.sh
omvm create tmp --no-image
omvm image delete default
omvm image create tmp default
omvm delete tmp -f
```

See [Images in filesystem.md](filesystem.md#images) for what is saved.

## OAuth localhost callbacks

1. Start the CLI login in the VM and leave it waiting for the callback. Find the port in the `redirect_uri` of the authorization URL.
2. In another host terminal, forward that port, for example `omvm forward myvm 49152`. The command stays in the foreground while forwarding.
3. Open the authorization URL shown by the CLI, unchanged, in a browser on the host. After logging in, press Ctrl+C in the forwarding terminal.

`forward` temporarily forwards the host's `127.0.0.1` to the same port in the guest. It needs no VM restart or `-p` setting.

## Troubleshooting

- If startup fails, check `<state directory>/<VM name>/console.log`.
- If macOS reports `VmSetup(VmCreate)`, check that `codesign -d --entitlements - --xml "$(command -v omvm)"` shows `com.apple.security.hypervisor` and that `sysctl -n kern.hv_support` prints `1`.
- If `create` failed partway, retry with `omvm start <VM name>` or delete the VM with `omvm delete <VM name> -f`.
- `omvm list` shows a VM with a corrupt config as `broken`. Delete it with `omvm delete <VM name> -f`.
- If a VM no longer boots, for example because sshd is broken, start it with `omvm start <VM name> --rescue` and repair `/rescue` through `omvm ssh <VM name>` (for example, `sudo chroot /rescue apt-get install --reinstall openssh-server`). Changes to `/` are discarded, and the SSH agent is not available. Run `omvm stop`, then `start` normally.
- If SSH disconnects during `run`, the VM may be out of memory. Add memory with, for example, `omvm update myvm --mem 3G`.
- If `omvm stop` does not finish, force it with `omvm stop <VM name> -f`.
- After upgrading `omvm`, restart running VMs with `omvm stop` and `omvm start`. Until then, `image create` cannot save them.
