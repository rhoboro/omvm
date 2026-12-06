# One More VM

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/one-more-vm-readme-dark.png">
  <img alt="One More VM" src="docs/images/one-more-vm-readme-white.png">
</picture>

English | [日本語](README.ja.md)

A small VM manager for local development. It runs Ubuntu VMs on Linux (KVM) and macOS (Hypervisor.framework, Apple silicon).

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

Create the config directory and add the files you need, based on the samples in [config/](config/). It can be left empty.

```bash
mkdir -p ~/.config/omvm
```

```text
~/.config/omvm
├── init.sh    # runs once after a VM is created
├── scripts    # run inside a VM, as in omvm run myvm docker
│   ├── docker.sh
│   └── ...
└── actions    # run on the host from a VM created with --actions
```

The basic workflow is shown below. See [docs/usage.md](docs/usage.md) for more, and [docs/recipes.md](docs/recipes.md) for recipes.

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
brew autoremove   # removes dependencies no longer needed
```

Remove this by hand:

- The `Include` line in `~/.ssh/config`
