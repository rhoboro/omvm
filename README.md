# One More VM

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/one-more-vm-readme-dark.png">
  <img alt="One More VM" src="docs/images/one-more-vm-readme-white.png">
</picture>

English | [日本語](README.ja.md)

One More VM (omvm) is a small VM manager for local development. It runs Ubuntu VMs on Linux (KVM) and macOS (Hypervisor.framework, Apple silicon).

AI agents work best when they can install the tools they need and change settings themselves. omvm gives them that freedom while restricting tools that need strong permissions, such as `gh`.

## Features

- Images: Save an initialized VM as an image so later VMs are created faster.
- SSH agent forwarding: Git and ssh inside the VM can sign with the host's SSH agent (`SSH_AUTH_SOCK`).
- SSH over vsock: No SSH port to assign per VM.
- Auto-start on SSH: A stopped VM starts when Zed or another client connects.
- Guest scripts: Run your shell scripts in a VM once after it is created, or any time with `omvm run`.
- Host actions: Keep powerful commands such as `gh` away from AI agents in the VM and let the VM run only the scripts you put on the host.
- Nested virtualization: With `--nested`, KVM is available inside the VM.
- Private networks: VMs on the same host reach each other by name, such as `db.omvm`.

## Setup

On macOS (Apple silicon), install with Homebrew. See [docs/installation.md](docs/installation.md) for building from source and for Linux.

```bash
brew install rhoboro/tap/omvm
omvm --version
```

The basic workflow is shown below.

```bash
# Create a VM and run a command in it
omvm create myvm
omvm ssh myvm
~$ uname -a
Linux localhost 6.18.60 #1 SMP Mon Jun  1 16:28:39 CEST 2026 aarch64 GNU/Linux
~$ logout
Connection to myvm.omvm closed.

# Stop and delete the VM
omvm stop myvm
omvm delete myvm
```

Add the line below at the top of `~/.ssh/config` to connect as `<VM name>.omvm` with the `ssh` command or from SSH clients such as Zed.

```sshconfig
Include ~/.local/share/omvm/*/ssh_config
```

### Customization

Put files in the config directory `~/.config/omvm` to set up new VMs and add commands to use with them.

- `init.sh`: Runs once inside a VM after it is created.
- Guest scripts: Run a script in `scripts/` inside a VM, as in `omvm run myvm docker`.
- Host actions: Call a script in `actions/` from a VM created with `--actions`; it runs on the host.

```text
~/.config/omvm
├── init.sh
├── scripts
│   ├── docker.sh
│   └── ...
└── actions
    ├── poweroff
    └── ...
```

See [docs/usage.md](docs/usage.md) for details and [docs/recipes.md](docs/recipes.md) for recipes.

## Non-goals

- Distributions other than Ubuntu
- Mounting host directories
- Joining the host network
- Features that need a resident management daemon
- Complex features that add dependencies

## Development

See [docs/development.md](docs/development.md).

## Uninstall

```bash
omvm delete --all -f
rm -rf ~/.local/share/omvm
rm -rf ~/.config/omvm
brew uninstall omvm
brew autoremove
```

Remove this by hand:

- The `Include` line in `~/.ssh/config`
