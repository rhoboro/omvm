# shellcheck shell=bash
check_data() {
    assert_eq 'project persisted' "$(guest -- cat persist)" 'project disk data'
    assert_eq 'root persisted' "$(guest -- cat /etc/omvm-e2e)" 'root overlay data'
}
disk_kib() { guest -- df -k /storage | awk 'NR==2 {print $2}'; }

group_update() {
    need_vm
    step 'Fail a resize after damaging its working copy; reboot and check the original'
    local disk_before disk_after disk_after_shrink listing resources ram_kib config
    disk_before=$(disk_kib)
    if omvm update "$vm" --disk 2; then fail 'live update unexpectedly succeeded'; fi
    omvm stop "$vm"
    listing=$(omvm list)
    if omvm update "$vm" --disk 2 --mem 128M; then fail 'invalid memory was accepted'; fi
    assert_eq "$listing" "$(omvm list)" 'invalid update kept original resources'
    if omvm update "$vm" --mem 768M --remove-port "$moved_http_port"; then fail 'unmapped port was removed'; fi
    if omvm update "$vm" --mem 768M -p "$http_port:80"; then fail 'duplicate host port was accepted'; fi
    assert_eq "$listing" "$(omvm list)" 'invalid port update kept original settings'
    mkdir "$scratch/bin"
    cat >"$scratch/bin/resize2fs" <<'RESIZE'
#!/bin/sh
: > "$1"
exit 42
RESIZE
    chmod +x "$scratch/bin/resize2fs"
    if PATH="$scratch/bin:$PATH" omvm update "$vm" --mem 768M --disk 2 >"$scratch/resize-error" 2>&1; then
        fail 'update unexpectedly succeeded'
    fi
    grep -q 'resize2fs.*42' "$scratch/resize-error" || fail "wrong resize error: $(cat "$scratch/resize-error")"
    assert_eq "$listing" "$(omvm list)" 'failed update kept original resources'
    omvm start "$vm"
    check_data

    step 'Resize cleanly, move the HTTP port, and start the VM again'
    omvm stop "$vm"
    omvm update "$vm" -p "$http_port:8080" --cpu 2 --mem 1G --disk 2 \
        --remove-port "$http_port" -p "$moved_http_port:8081"
    resources=$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $3 FS $4 FS $5 FS $9}')
    assert_eq $'2\t1024\t2/2\t'"$http_port:8080,$moved_http_port:8081" "$resources" 'updated resources'
    omvm update "$vm" --remove-port "$http_port" --remove-port "$moved_http_port" -p "$moved_http_port:8080"
    assert_eq "$moved_http_port:8080" \
        "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $9}')" 'replaced port mapping'
    omvm start "$vm"
    assert_eq 2 "$(guest -- grep -c '^processor' /proc/cpuinfo)" 'resized vCPU count'
    ram_kib=$(guest -- cat /proc/meminfo | awk '/^MemTotal:/ {print $2}')
    (( ram_kib > 800000 && ram_kib <= 1048576 )) || fail 'guest RAM is not 1024 MiB'
    disk_after=$(disk_kib)
    (( disk_after > disk_before )) || fail 'guest storage filesystem did not grow'
    check_data
    serve_http
    assert_eq 'project persisted' "$(get_http "$moved_http_port")" 'HTTP on the moved port'
    if curl --noproxy '*' -fs --max-time 3 "http://127.0.0.1:$http_port/persist"; then
        fail 'old HTTP port is still forwarded'
    fi

    step 'Turn the SSH agent and host actions off and on with update'
    omvm stop "$vm"
    omvm update "$vm" --no-ssh-agent --no-actions
    assert_eq $'off\toff' "$(listed_settings "$vm")" 'listed settings'
    (unset SSH_AUTH_SOCK; omvm start "$vm")
    guest -- sh -ec 'test ! -e /run/ssh-agent.sock; test ! -e /run/omvm/bin'
    [[ ! -e $OMVM_HOME/$vm/action.sock ]] || fail 'host action socket exists after --no-actions'
    omvm stop "$vm"
    omvm update "$vm" --ssh-agent --actions
    assert_eq $'on\ton' "$(listed_settings "$vm")" 'listed settings'
    if (unset SSH_AUTH_SOCK; omvm start "$vm" 2>"$scratch/agent-start"); then fail 'start accepted a missing agent'; fi
    grep -q 'SSH agent has no usable keys' "$scratch/agent-start"
    omvm start "$vm"
    assert_eq "$(ssh-add -L)" "$(guest -- ssh-add -L)" 'agent keys after update --ssh-agent'
    assert_eq restored "$(guest -- sh -c 'printf restored | omvm-action host-cat')" 'host action after update --actions'

    step 'Shrink storage, grow the overlay, and read the existing files'
    assert_eq "$vm" "$(omvm stop --all)" 'stopped all running VMs'
    assert_eq stopped "$(listed_state "$vm")" 'stopped VM'
    config=$(cat "$OMVM_HOME/$vm/config")
    # Make the second resize fail after the first one commits.
    mv "$OMVM_HOME/$vm/storage.img" "$OMVM_HOME/$vm/storage.saved"
    if omvm update "$vm" --overlay 3 --disk 1 --mem 768M >"$scratch/partial-update" 2>&1; then
        fail 'update unexpectedly succeeded with no storage image'
    fi
    grep -q '^Applied before failure: overlay=3 GiB$' "$scratch/partial-update" ||
        fail "missing partial update report: $(cat "$scratch/partial-update")"
    assert_eq "$config" "$(cat "$OMVM_HOME/$vm/config")" 'partial update kept the original config'
    if omvm update "$vm" --overlay 3 --disk 1 >"$scratch/noop-update" 2>&1; then
        fail 'retry unexpectedly succeeded with no storage image'
    fi
    if grep -q '^Applied before failure:' "$scratch/noop-update"; then
        fail 'retry reported an unchanged overlay as resized'
    fi
    mv "$OMVM_HOME/$vm/storage.saved" "$OMVM_HOME/$vm/storage.img"
    omvm update "$vm" --disk 1
    assert_eq '1/3' "$(listed_disks "$vm")" 'resized disk sizes'
    assert_eq "$config" "$(cat "$OMVM_HOME/$vm/config")" 'disk-only update kept CPU and RAM config'
    omvm start "$vm"
    disk_after_shrink=$(disk_kib)
    (( disk_after_shrink < disk_after )) || fail 'guest storage filesystem did not shrink'
    check_data
}
