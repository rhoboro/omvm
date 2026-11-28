sudo apt-get update
# The C compiler links Rust programs and builds C dependencies.
sudo apt-get install -y --no-install-recommends curl ca-certificates gcc libc6-dev
installer=$(mktemp)
trap 'rm -f "$installer"' EXIT
curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs -o "$installer"
# rustup adds ~/.cargo/bin to PATH in ~/.profile and ~/.bashrc.
sh "$installer" -y --component rust-analyzer
# shellcheck disable=SC1090 # Created by rustup.
. ~/.cargo/env
rustc --version
cargo --version
rust-analyzer --version
