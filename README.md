# One More VM

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/one-more-vm-readme-dark.png">
  <img alt="One More VM" src="docs/images/one-more-vm-readme-white.png">
</picture>

English | [日本語](README.ja.md)

A small VM manager for local development. It runs Ubuntu VMs on Linux (KVM) and macOS (Hypervisor.framework, Apple silicon).

Git and ssh inside the guest can sign with the host's SSH agent (`SSH_AUTH_SOCK`).

## Setup

The example below is for macOS. See [docs/installation.md](docs/installation.md) for details and for Linux.

```bash
brew install rhoboro/tap/omvm
omvm --version
```

## Usage

```bash
# Copy the sample guest scripts and host actions
mkdir -p ~/.config/omvm
cp -R config/. ~/.config/omvm/
# Build the base (otherwise the first create builds it)
omvm init
# Create a VM and run ~/.config/omvm/init.sh in it
omvm create myvm --ssh-agent --actions -p 8080:8080
omvm ssh myvm
# Install and set up Docker by running ~/.config/omvm/scripts/docker.sh
omvm run myvm docker

# Save the VM, with init.sh already run, as the default image
omvm image create myvm default
# The default image is used automatically when it exists
omvm create myvm2 --ssh-agent --actions -p 8081:8080
```

`~/.config/omvm/init.sh` runs automatically, once, after a VM is created. If you save a VM that has run it with `omvm image create myvm default`, later `omvm create` commands start from that `default` image and finish much sooner.

`omvm run` runs `~/.config/omvm/scripts/NAME.sh` inside a VM. See [Guest scripts](docs/installation.md#guest-scripts).

In a VM created with `--actions`, the guest command `NAME` runs `~/.config/omvm/actions/NAME` on the host. See [Host actions](docs/installation.md#host-actions).

### SSH configuration for external clients

Add an `Include` line to the top of `~/.ssh/config` to connect with `ssh <VM name>.omvm`. See [Zed and external SSH clients](docs/installation.md#zed-and-external-ssh-clients).

## Non-goals

- Distributions other than Ubuntu
- Mounting host directories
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
