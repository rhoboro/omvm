# shellcheck shell=bash
group_lifecycle() {
    local init=$OMVM_CONFIG_DIR/init.sh
    need_vm
    step 'Run init.sh at create, then run hooks in a VM without an SSH agent'
    printf 'touch ~/init-ran\n' >"$init"
    (unset SSH_AUTH_SOCK; omvm create "$copy" "${small_vm[@]}")
    rm -- "$init"
    on "$copy" -- sh -ec 'test ! -e /home/ubuntu/app/persist
        test ! -e /etc/omvm-e2e
        test -f /home/ubuntu/init-ran
        test ! -S /run/ssh-agent.sock
        sudo mkdir -p /etc/omvm/start.d /etc/omvm/stop.d
        printf "#!/bin/sh\ntouch /run/no-agent-hook-ran\n" | sudo tee /etc/omvm/start.d/no-agent-test >/dev/null
        printf "#!/bin/sh\ntouch /home/ubuntu/stop-hook-ran\n" | sudo tee /etc/omvm/stop.d/e2e-test >/dev/null
        sudo chmod +x /etc/omvm/start.d/no-agent-test /etc/omvm/stop.d/e2e-test'
    [[ $(on "$copy" -- sudo ssh-keygen -y -f /run/omvm/ssh_host_ed25519_key) != "$host_key" ]] ||
        fail 'new VM reused the source host key'
    omvm stop "$copy"
    # ext4's needs_recovery flag (0x4) stays set unless the disk was unmounted.
    local disk
    for disk in overlay storage; do
        (( ($(od -An -tu1 -j1120 -N1 "$OMVM_HOME/$copy/$disk.img") & 4) == 0 )) ||
            fail "stop did not unmount $disk.img"
    done
    # An available host agent must not be connected after reopening either.
    omvm start "$copy"
    # Start hooks run in the background during boot.
    # shellcheck disable=SC2016 # The guest expands the command substitution.
    local check_hooks='for _ in $(seq 1 50); do test -e /run/no-agent-hook-ran && break; sleep 0.1; done
        test -e /run/no-agent-hook-ran; test -e /home/ubuntu/stop-hook-ran'
    on "$copy" -- sh -ec "$check_hooks; test ! -S /run/ssh-agent.sock"
    # shellcheck disable=SC2016 # The guest expands the variable.
    printf '%s\n' 'test -z "${SSH_AUTH_SOCK+x}"' | omvm ssh "$copy"

    step 'Run hooks that are absolute links'
    on "$copy" -- sudo sh -ec 'mkdir /opt/hooks
        mv /etc/omvm/start.d/no-agent-test /opt/hooks/start
        mv /etc/omvm/stop.d/e2e-test /opt/hooks/stop
        ln -s /opt/hooks/start /etc/omvm/start.d/linked
        ln -s /opt/hooks/stop /etc/omvm/stop.d/linked
        rm /home/ubuntu/stop-hook-ran'
    restart_vm "$copy"
    on "$copy" -- sh -ec "$check_hooks"

    step 'Stop the guest cleanly when the worker gets SIGTERM'
    # Unsynced writes are lost unless the guest powers off cleanly.
    on "$copy" -- sh -ec 'rm /home/ubuntu/stop-hook-ran; echo unsynced >/home/ubuntu/term-test'
    kill -TERM "$(head -1 "$OMVM_HOME/$copy/lease")"
    wait_stopped "$copy" 0.1 'worker did not stop after SIGTERM'
    omvm start "$copy"
    # shellcheck disable=SC2016 # The guest expands the command substitution.
    on "$copy" -- sh -ec 'test -e /home/ubuntu/stop-hook-ran; test "$(cat /home/ubuntu/term-test)" = unsynced'

    step 'Connect to and start a VM that is stopping after SIGTERM'
    local boot connect
    # Keeps sshd up for a while after the stop request.
    on "$copy" -- sudo sh -ec 'printf "#!/bin/sh\nsleep 2\n" >/etc/omvm/stop.d/slow; chmod +x /etc/omvm/stop.d/slow'
    # As when an editor reopens at once, during the hooks and after sshd is gone.
    for connect in 0 2.2 start; do
        boot=$(on "$copy" -- cat /proc/sys/kernel/random/boot_id)
        kill -TERM "$(head -1 "$OMVM_HOME/$copy/lease")"
        if [[ $connect == start ]]; then sleep 0.5; omvm start "$copy"; else sleep "$connect"; fi
        [[ $(ssh -F "$scratch/ssh_config" -o BatchMode=yes -o ConnectTimeout=30 "$copy.omvm" \
            cat /proc/sys/kernel/random/boot_id) != "$boot" ]] || fail "connected to the stopping guest ($connect)"
    done
    omvm delete "$copy" -f

    step 'List and delete VMs whose configuration is broken or missing'
    local broken action create_pid start_pid waiting_pid
    for broken in invalid missing; do
        omvm create "$copy" "${small_vm[@]}"
        # A hung guest must not delay deletion.
        on "$copy" -- sh -c 'sudo mkdir -p /etc/omvm/stop.d; printf "#!/bin/sh\nsleep 300\n" | sudo tee /etc/omvm/stop.d/hang >/dev/null; sudo chmod +x /etc/omvm/stop.d/hang'
        if [[ $broken == invalid ]]; then echo invalid >"$OMVM_HOME/$copy/config"; else rm -- "$OMVM_HOME/$copy/config"; fi
        assert_eq $'broken\t?' "$(omvm list | awk -F '\t' -v vm="$copy" '$1 == vm {print $2 FS $3}')" 'broken VM'
        assert_eq running "$(listed_state "$vm")" 'other VM'
        if omvm start "$copy" 2>/dev/null; then fail 'start accepted a broken configuration'; fi
        if omvm delete "$copy" 2>/dev/null; then fail 'delete removed a running VM without -f'; fi
        SECONDS=0
        omvm delete "$copy" -f
        (( SECONDS < 10 )) || fail "delete -f took ${SECONDS}s"
        [[ ! -e $OMVM_HOME/$copy ]] || fail 'broken VM was not deleted'
    done
    mkdir -p "$OMVM_HOME/unrelated/sub"
    [[ $(omvm list) != *unrelated* ]] || fail 'a directory that is not a VM is listed'
    if omvm delete unrelated -f 2>/dev/null; then fail 'delete accepted a directory that is not a VM'; fi
    [[ -d $OMVM_HOME/unrelated/sub ]] || fail 'delete removed a directory that is not a VM'

    step 'Interrupt a hanging init.sh'
    for action in stop delete; do
        printf 'touch /tmp/init-started\nsleep 300\n' >"$init"
        omvm create "$copy" --no-image "${small_vm[@]}" 2>"$scratch/hung-create" &
        create_pid=$!
        poll grep -q 'running init.sh' "$scratch/hung-create" || true
        # shellcheck disable=SC2016 # The guest expands the variable.
        on "$copy" -- sh -c 'for _ in $(seq 1 50); do test -e /tmp/init-started && exit; sleep 0.1; done; exit 1'
        expect_error 'init.sh is running' stop "$copy"
        expect_error 'init.sh is running' image create "$copy" during-init
        if [[ $action == stop ]]; then
            printf 'exit 0\n' >"$init"
            omvm start "$copy" >"$scratch/waiting-start" 2>&1 &
            waiting_pid=$!
            poll grep -q 'waiting for init.sh' "$scratch/waiting-start" || true
            grep -q 'waiting for init.sh' "$scratch/waiting-start" || fail 'second start did not wait for init.sh'
        fi
        SECONDS=0
        omvm "$action" "$copy" -f
        (( SECONDS < 15 )) || fail "$action -f took ${SECONDS}s during init.sh"
        if wait "$create_pid"; then fail 'create succeeded although init.sh was interrupted'; fi
        if [[ $action == stop ]]; then
            if wait "$waiting_pid"; then fail 'waiting start succeeded after stop -f'; fi
            grep -q 'VM stopped or restarted during guest setup' "$scratch/waiting-start"
            assert_eq stopped "$(listed_state "$copy")" 'VM after stop -f'
            [[ ! -e $OMVM_HOME/$copy/provisioned ]] || fail 'interrupted init.sh was recorded'
            printf 'echo run >> ~/init-count\nsleep 2\n' >"$init"
            omvm start "$copy" &
            start_pid=$!
            omvm start "$copy"
            wait "$start_pid"
            assert_eq 1 "$(on "$copy" -- grep -c run /home/ubuntu/init-count)" 'concurrent starts ran init.sh once'
            omvm delete "$copy" -f
        fi
    done
    rm -- "$init"

    step 'Stop and rescue a VM whose root is broken'
    omvm create "$copy" --no-image --actions "${small_vm[@]}"
    on "$copy" -- sh -ec 'echo kept > /home/ubuntu/kept
        sudo mkdir -p /etc/omvm/stop.d
        printf "#!/bin/sh\nexit 1\n" | sudo tee /etc/omvm/stop.d/fails >/dev/null
        sudo chmod +x /etc/omvm/stop.d/fails'
    omvm stop "$copy" 2>"$scratch/stop-hook"
    grep -q 'stop.d/fails failed' "$scratch/stop-hook" || fail 'stop did not report the failed hook'
    omvm start "$copy"
    # Neither SSH, socat, nor any shell is left.
    on "$copy" -- sudo rm -f /usr/sbin/sshd /usr/lib/openssh/sshd-session /usr/bin/socat /usr/bin/dash /usr/bin/bash
    SECONDS=0
    omvm stop "$copy"
    (( SECONDS < 10 )) || fail "stopping a broken VM took ${SECONDS}s"
    if omvm start "$copy" 2>/dev/null; then fail 'a VM without sshd started'; fi
    omvm start "$copy" --rescue
    [[ ! -e $OMVM_HOME/$copy/action.sock ]] || fail 'host action socket exists in rescue mode'
    on "$copy" -- test ! -e /run/omvm/bin
    assert_eq on "$(omvm list | awk -F '\t' -v vm="$copy" '$1 == vm {print $8}')" 'saved action setting in rescue mode'
    expect_error 'in rescue mode' start "$copy"
    assert_eq kept "$(on "$copy" -- cat /rescue/home/ubuntu/kept)" 'file in the rescued system'
    # shellcheck disable=SC2016 # The guest expands the variable.
    on "$copy" -- sh -ec 'touch /home/ubuntu/discarded
        for file in /usr/sbin/sshd /usr/lib/openssh/sshd-session /usr/bin/socat /usr/bin/dash /usr/bin/bash; do sudo cp -a "$file" "/rescue$file"; done
        sudo chroot /rescue /bin/sh -c "dpkg --version >/dev/null && test -c /dev/null && test -d /proc/1"'
    restart_vm "$copy"
    if omvm start "$copy" --rescue 2>/dev/null; then fail 'rescue accepted a running VM'; fi
    on "$copy" -- sh -ec 'test -f /home/ubuntu/kept; test ! -e /home/ubuntu/discarded; test ! -e /rescue'
    assert_eq restored "$(on "$copy" -- sh -c 'printf restored | omvm-action host-cat')" 'host action after rescue'
    omvm stop "$copy"
    # A damaged overlay still boots for a rescue.
    dd if=/dev/zero of="$OMVM_HOME/$copy/overlay.img" bs=1024 count=8 conv=notrunc 2>/dev/null
    if omvm start "$copy" 2>/dev/null; then fail 'a VM with a damaged overlay started'; fi
    omvm start "$copy" --rescue
    on "$copy" -- true
    omvm stop "$copy"
    omvm delete "$copy"
}
