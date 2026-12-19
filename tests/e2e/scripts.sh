# shellcheck shell=bash
group_scripts() {
    need_vm
    step 'Clone a local Git fixture'
    local commit branch expected status actual attempt
    guest_apt git
    guest -- sh -ec 'git init -q /home/ubuntu/e2e-repo && cd /home/ubuntu/e2e-repo
        printf "local clone content\n" > fixture.txt && git add fixture.txt
        git -c user.name="One More VM E2E" -c user.email=omvm-e2e@example.invalid commit -qm "E2E fixture"'
    # omvm logs in with the VM key, so a local clone needs no host agent.
    (unset SSH_AUTH_SOCK; omvm run "$vm" clone /home/ubuntu/e2e-repo /home/ubuntu/cloned)
    assert_eq 'local clone content' "$(guest -w /home/ubuntu/cloned -- cat fixture.txt)" 'cloned file'
    commit=$(guest -w /home/ubuntu/e2e-repo -- git rev-parse HEAD)
    assert_eq "$commit" "$(guest -w /home/ubuntu/cloned -- git rev-parse HEAD)" 'cloned commit'

    step 'Run host actions from the guest'
    # The action's stdin is the guest's, which must end.
    branch=$(guest -w /home/ubuntu/cloned -- git symbolic-ref --short HEAD)
    expected=$(printf '<%s>\n' "${args[@]}"
        printf '%s\n' OMVM_VM=$vm OMVM_PWD=/home/ubuntu/cloned/sub OMVM_UID=1000 OMVM_GID=1000 \
            OMVM_GIT_ROOT=/home/ubuntu/cloned "OMVM_GIT_BRANCH=$branch" "OMVM_GIT_HEAD=$commit" \
            OMVM_GIT_REMOTE=origin OMVM_GIT_REMOTE_URL=/home/ubuntu/e2e-repo stderr)
    assert_eq "$expected" "$(guest -w /home/ubuntu/cloned/sub -- context "${args[@]}" </dev/null)" 'action context'
    assert_eq "<>
OMVM_VM=$vm
OMVM_PWD=/tmp" "$(guest -w /tmp -- omvm-action context '' </dev/null | head -3)" 'action outside Git'
    assert_eq 500000 "$(guest -- sh -c 'head -c 500000 /dev/zero | host-cat | wc -c')" 'action stdin'
    assert_eq 'context
exit-status
host-cat
    Prints stdin.
id
slow
stream' "$(guest -- omvm-action)" 'action list'
    assert_eq 'omvm-action: no action missing' "$(guest -- omvm-action missing </dev/null)" 'missing action'
    status=0
    guest -- omvm-action missing </dev/null >/dev/null || status=$?
    assert_eq 255 "$status" 'missing action status'
    status=0
    actual=$(guest -- exit-status 8 </dev/null) || status=$?
    assert_eq 'exit 8' "$actual" 'action output before the status'
    assert_eq 8 "$status" 'action exit status'
    # Output arrives as the action writes it, not once it exits.
    # shellcheck disable=SC2016 # Expanded by the guest.
    actual=$(guest -- sh -c 'stream </dev/null | while read -r line; do echo "$line $(date +%s)"; done')
    (( $(awk '$1 == "done" {print $2}' <<<"$actual") - $(awk '$1 == "started" {print $2}' <<<"$actual") >= 2 )) ||
        fail "action output was held until the action ended: $actual"
    # Host actions come after the guest's commands.
    assert_eq /usr/bin/id "$(guest -- sh -c 'command -v id')" 'guest command before action'
    assert_eq host "$(guest -- omvm-action id </dev/null)" 'action shadowed by a guest command'
    assert_eq 'omvm-action: too many actions running' "$(guest -- sh -c '
        for _ in 1 2 3 4; do slow </dev/null >/dev/null & done
        sleep 2; slow </dev/null; wait')" 'actions at once'

    step 'Daemons started by scripts and hooks do not keep the setup lock'
    # shellcheck disable=SC2016 # The guest expands its positional parameters.
    printf '%s\n' 'sleep 300 </dev/null >/dev/null 2>&1 &' 'printf "<%s>" "$@"' 'exit 7' >"$OMVM_CONFIG_DIR/scripts/daemon.sh"
    for attempt in 1 2; do
        status=0
        SECONDS=0
        actual=$(omvm run "$vm" daemon 'a b' '') || status=$?
        assert_eq '<a b><>' "$actual" "script arguments ($attempt)"
        assert_eq 7 "$status" "script exit status ($attempt)"
        (( SECONDS < 10 )) || fail 'a daemon kept the setup lock'
    done
    guest -- sh -ec 'sudo mkdir -p /etc/omvm/start.d
        printf "#!/bin/sh\nsleep 300 &\n" | sudo tee /etc/omvm/start.d/daemon >/dev/null
        sudo chmod +x /etc/omvm/start.d/daemon'
    omvm stop "$vm"
    omvm start "$vm"
    guest -- timeout 10 flock /run/omvm/setup.lock true || fail 'a start hook daemon kept the setup lock'
    guest -- sudo rm /etc/omvm/start.d/daemon
}
