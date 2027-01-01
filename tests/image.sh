#!/bin/sh
# Creates the e2e-tools image, which the E2E tests and the benchmarks use.
set -eu
OMVM_CONFIG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/omvm-image.XXXXXX")
export OMVM_CONFIG_DIR
trap 'rm -rf "$OMVM_CONFIG_DIR"' EXIT
cp -R "$(dirname "$0")/scripts" "$OMVM_CONFIG_DIR/"
echo 'sudo apt-get update && sudo apt-get install -y --no-install-recommends busybox-static git' >"$OMVM_CONFIG_DIR/init.sh"
omvm=${OMVM_BIN:-omvm}
"$omvm" create e2e-tools --no-image --mem 1536M --disk 1 --overlay 2
"$omvm" run e2e-tools docker
"$omvm" image create e2e-tools e2e-tools
"$omvm" delete e2e-tools -f
