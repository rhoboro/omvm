#!/bin/sh
# Checks how omvm-init keeps the guest's resolv.conf, without a VM.
set -eu
init=$(dirname "$0")/../guest/omvm-init
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
layer=$root
mkdir "$root/etc"
conf=$root/etc/resolv.conf
eval "$(sed -n '/^write_resolv_conf() {$/,/^}$/p' "$init")"
# Runs the function's applets with the host's tools.
busybox() { "$@"; }

# Boots with NAT on at $1, or without NAT and the default $1.
nat() { DNS=$1 ADDRESS=set write_resolv_conf; }
no_nat() { DNS=$1 ADDRESS='' write_resolv_conf; }
fresh() { rm -f "$conf" "$layer/resolv.conf"; }
# check EXPECTED WHAT: "missing" or the content of resolv.conf.
check() {
    actual=missing
    if [ -e "$conf" ]; then actual=$(cat "$conf"); fi
    [ "$actual" = "$1" ] || { printf '%s: expected "%s", got "%s"\n' "$2" "$1" "$actual" >&2; exit 1; }
}

fresh
nat 10.0.2.2
check 'nameserver 10.0.2.2' 'first boot'
nat 192.168.240.2
check 'nameserver 192.168.240.2' 'another subnet'
no_nat 10.0.2.2
check missing 'recorded file without NAT'

fresh
echo 'nameserver 10.0.2.2' >"$conf"
no_nat 10.0.2.2
check missing 'file of an older omvm without NAT'

fresh
echo 'nameserver 10.0.2.2' >"$root/etc/resolv.user"
ln -s resolv.user "$conf"
no_nat 10.0.2.2
[ -L "$conf" ] || { echo 'removed a link without NAT' >&2; exit 1; }
rm "$conf" "$root/etc/resolv.user"

fresh
echo 'nameserver 192.168.50.53' >"$conf"
no_nat 10.0.2.2
check 'nameserver 192.168.50.53' "user's file without a record"

# Written by an older omvm on a custom subnet: not recognizable, on this boot or later.
fresh
echo 'nameserver 192.168.240.2' >"$conf"
no_nat 10.0.2.2
check 'nameserver 192.168.240.2' 'unrecognized custom DNS'
[ -z "$(cat "$layer/resolv.conf")" ] || { echo 'recorded custom DNS as written by omvm' >&2; exit 1; }
no_nat 192.168.240.2
check 'nameserver 192.168.240.2' 'custom DNS on a later boot with its subnet'
