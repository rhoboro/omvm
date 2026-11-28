sudo apt-get update
sudo apt-get install -y --no-install-recommends curl ca-certificates
installer=$(mktemp)
trap 'rm -f "$installer"' EXIT
# Installs ~/.local/bin/mise; the installer verifies the release's checksum.
curl -fsSL https://mise.run -o "$installer"
sh "$installer"
# shellcheck disable=SC2016 # Expanded by bash, not by omvm run.
activate='eval "$(~/.local/bin/mise activate bash)"'
# Skip the line if it is already there, so the script can run again.
grep -qxF "$activate" ~/.bashrc || echo "$activate" >> ~/.bashrc
~/.local/bin/mise --version
