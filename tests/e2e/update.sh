# shellcheck shell=bash
check_data() {
    assert_eq 'project persisted' "$(guest -- cat persist)" 'project disk data'
    assert_eq 'root persisted' "$(guest -- cat /etc/omvm-e2e)" 'root overlay data'
}
disk_kib() { guest -- df -k /storage | awk 'NR==2 {print $2}'; }

group_update() {
    need_vm
    step 'Resize, move the HTTP port, and turn the SSH agent and host actions off'
    local disk_before disk_after disk_after_shrink ram_kib
    disk_before=$(disk_kib)
    omvm stop "$vm"
    omvm update "$vm" --cpu 2 --mem 1G --disk 2 --remove-port "$http_port" -p "$moved_http_port:8080" \
        --no-ssh-agent --no-actions
    (unset SSH_AUTH_SOCK; omvm start "$vm")
    assert_eq 2 "$(guest -- grep -c '^processor' /proc/cpuinfo)" 'resized vCPU count'
    ram_kib=$(guest -- cat /proc/meminfo | awk '/^MemTotal:/ {print $2}')
    (( ram_kib > 800000 && ram_kib <= 1048576 )) || fail 'guest RAM is not 1024 MiB'
    disk_after=$(disk_kib)
    (( disk_after > disk_before )) || fail 'guest storage filesystem did not grow'
    check_data
    check_http 'HTTP on the moved port' "$moved_http_port"
    if curl --noproxy '*' -fs --max-time 3 "http://127.0.0.1:$http_port/persist"; then
        fail 'old HTTP port is still forwarded'
    fi
    guest -- sh -ec 'test ! -e /run/ssh-agent.sock; test ! -e /run/omvm/bin'
    [[ ! -e $OMVM_HOME/$vm/action.sock ]] || fail 'host action socket exists after --no-actions'

    step 'Shrink storage, grow the overlay, and turn the SSH agent and host actions on'
    assert_eq "$vm" "$(omvm stop --all)" 'stopped all running VMs'
    omvm update "$vm" --overlay 3 --disk 1 --ssh-agent --actions
    (unset SSH_AUTH_SOCK; expect_error 'SSH agent has no usable keys' start "$vm")
    omvm start "$vm"
    disk_after_shrink=$(disk_kib)
    (( disk_after_shrink < disk_after )) || fail 'guest storage filesystem did not shrink'
    check_data
    assert_eq "$(ssh-add -L)" "$(guest -- ssh-add -L)" 'agent keys after update --ssh-agent'
    assert_eq restored "$(guest -- sh -c 'printf restored | omvm-action host-cat')" 'host action after update --actions'
}
