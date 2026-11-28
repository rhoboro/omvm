#!/bin/sh
# macOS linker wrapper: link with cc, then ad-hoc sign the output with the
# Hypervisor entitlement. build.rs runs before linking, so it cannot sign the final binary.
set -eu
cc -Wl,-dead_strip -Wl,-x -Wl,-S -Wl,-no_adhoc_codesign "$@"

out=
prev=
for arg in "$@"; do
    if [ "$prev" = "-o" ]; then
        out=$arg
    fi
    prev=$arg
done
[ -n "$out" ] || exit 0

root=$(cd "$(dirname "$0")/.." && pwd)
codesign --force --sign - --entitlements "$root/macos-entitlements.plist" "$out"
