# shellcheck shell=bash
group_transfer() {
    need_vm
    step 'Refuse to export a running VM'
    if omvm export "$vm" >/dev/null; then fail 'exported a running VM'; fi

    step 'Import an exported VM under another name and start it over SSH'
    guest -- sh -c 'printf "storage persisted\n" | sudo tee /storage/e2e >/dev/null'
    # As left by private networks of the exporting host.
    guest -- sh -c 'printf "# BEGIN omvm networks\n192.0.2.1 old.omvm\n# END omvm networks\n" | sudo tee -a /etc/hosts >/dev/null'
    omvm stop "$vm"
    omvm export "$vm" | omvm import "$copy"
    assert_eq "$(listed_disks "$vm")" "$(listed_disks "$copy")" 'imported disk sizes'
    local disk source imported
    for disk in base overlay storage; do
        cmp "$OMVM_HOME/$vm/$disk.img" "$OMVM_HOME/$copy/$disk.img" || fail "$disk.img changed"
        source=$(du -k "$OMVM_HOME/$vm/$disk.img" | cut -f1)
        imported=$(du -k "$OMVM_HOME/$copy/$disk.img" | cut -f1)
        ((imported <= source + 1024)) || fail "$disk.img takes $imported KiB instead of $source KiB"
    done
    assert_eq 'project persisted' "$(on "$copy" -- cat persist)" 'imported project directory'
    assert_eq 'storage persisted' "$(on "$copy" -- cat /storage/e2e)" 'imported storage'
    on "$copy" -- sh -c '! grep -q old.omvm /etc/hosts' || fail 'names of the old networks remain'
    omvm delete "$copy" -f

    step 'Publish nothing from a truncated archive'
    if omvm export "$vm" | head -c 1000000 | omvm import "$copy"; then fail 'imported a truncated archive'; fi
    [[ ! -e $OMVM_HOME/$copy ]] || fail 'a truncated archive published a VM'
    omvm start "$vm"
}
