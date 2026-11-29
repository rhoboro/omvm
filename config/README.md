# Sample configuration

English | [日本語](README.ja.md)

Sample files for `~/.config/omvm/`. See [Guest scripts](../docs/usage.md#guest-scripts) and [Host actions](../docs/usage.md#host-actions).

## `init.sh`

A script that runs once after a VM is created.

- Installs `ca-certificates`, `curl`, and `git`.
- Adds GitHub's SSH host key to `~/.ssh/known_hosts`.
- Includes commented-out settings for the Git user name and email.

## `scripts/`

Scripts you can run with `omvm run NAME SCRIPT [ARG...]`.

| Script | Summary |
| --- | --- |
| `clone.sh REPO [DIR]` | Clone a repository |
| `mise.sh` | Set up mise |
| `rust.sh` | Set up Rust |
| `docker.sh` | Set up Docker |

- `clone.sh`: `org/repo` becomes `git@github.com:org/repo.git`. Without `DIR`, clones into `~/apps/`.
- `docker.sh`: Stores data in `/storage`. Starts the daemons whenever the VM starts. `docker` works without `sudo` after you log in again.

## `actions/`

Host actions for VMs created with `--actions`. In the guest, you can run them as the command `NAME`.

| Action | Summary |
| --- | --- |
| `gopen` | Open the GitHub repository in a browser |
| `main-pr` | Open a pull request to main |

- `gopen`, `main-pr`: Use the host's `gh`.
- `main-pr`: Takes only `--title`, `--body`, `--body-file -`, and `--draft`.
