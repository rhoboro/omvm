# shellcheck shell=bash
action_process_gone() { ! action_process_alive "$1"; }
assert_action_gone() {
    local tag=$1 role
    for role in leader child monitor; do
        [[ -s $action_pids/$tag.$role.pid ]] || fail "host action process did not report a PID: $tag.$role"
        poll action_process_gone "$action_pids/$tag.$role.pid" || fail "host action process survived: $tag.$role"
    done
}
wait_for_action_job() {
    local tag=$1 role
    shift
    for role in leader child monitor "$@"; do
        poll action_process_alive "$action_pids/$tag.$role.pid" || fail "host action process did not start: $tag.$role"
    done
}
start_action_for_shutdown() {
    # The guest is about to be destroyed: do not wait for its action via SSH.
    # shellcheck disable=SC2016 # The guest expands the tag.
    on "$copy" -- sh -c 'nohup omvm-action lifecycle-job escape "$1" </dev/null >/tmp/omvm-action-shutdown.log 2>&1 &' _ "$1" </dev/null
    wait_for_action_job "$1" daemon
}

group_actions() {
    # Keep fixtures out of the exact guest action list checked by group_scripts.
    step 'Create a base-only VM with action lifecycle fixtures'
    mkdir "$action_pids"
    cat >"$actions/lifecycle-job" <<'PYTHON'
#!/usr/bin/env python3
import os
from pathlib import Path
import signal
import sys
import time

mode, tag = sys.argv[1:]
root = Path.home() / "action-pids"


def publish(role, pid):
    path = root / (tag + "." + role + ".pid")
    tmp = path.with_suffix(".tmp")
    tmp.write_text(str(pid) + "\n")
    tmp.replace(path)


# Exercise the escalation to SIGKILL rather than cooperating with SIGTERM.
signal.signal(signal.SIGTERM, signal.SIG_IGN)
for role in (("child", "daemon") if mode == "escape" else ("child",)):
    if os.fork() == 0:
        if role == "daemon":
            os.setsid()
            with open(os.devnull, "r+b", buffering=0) as devnull:
                for fd in (0, 1, 2):
                    os.dup2(devnull.fileno(), fd)
        publish(role, os.getpid())
        time.sleep(90)
        os._exit(0)
publish("monitor", os.getppid())
publish("leader", os.getpid())
if mode == "finish":
    # Report the child before the leader exits; leave the child's output FDs open.
    deadline = time.monotonic() + 5
    while not (root / (tag + ".child.pid")).exists():
        if time.monotonic() >= deadline:
            sys.exit(99)
        time.sleep(0.01)
    sys.stdout.buffer.write(sys.stdin.buffer.read())
    sys.stdout.flush()
    print("host stderr", file=sys.stderr)
    sys.exit(37)
time.sleep(90)
PYTHON
    chmod +x "$actions/lifecycle-job"
    ln -s lifecycle-job "$actions/lifecycle-job-alt"
    local running_bin="$scratch/action-omvm" original_bin
    original_bin=$(command -v "$bin")
    [[ $original_bin == /* ]] || original_bin="$PWD/$original_bin"
    cp "$original_bin" "$running_bin"
    HOME="$scratch/home" "$running_bin" create "$copy" --no-image --actions "${small_vm[@]}"
    step 'Keep host actions working after the binary that started the VM is replaced'
    {
        printf '%s\n' '#!/bin/bash' "[[ \$1 != __action_monitor ]] || exit 71"
        printf 'exec %q "$@"\n' "$original_bin"
    } >"$running_bin.new"
    chmod +x "$running_bin.new"
    mv "$running_bin.new" "$running_bin"
    assert_eq host "$(on "$copy" -- omvm-action id </dev/null)" 'action after binary replacement'

    step 'Deliver SIGTERM to a host action'
    # shellcheck disable=SC2016 # Expanded by the action.
    printf '#!/bin/sh\nkill "$$"\necho survived\n' >"$actions/terminate"
    chmod +x "$actions/terminate"
    local terminated=0
    on "$copy" -- omvm-action terminate </dev/null || terminated=$?
    assert_eq 143 "$terminated" 'exit status of an action that got SIGTERM'

    step 'List four occupied action slots, refuse a fifth, and cancel by ID'
    local i name rows id job status actual worker monitor fd jobs=()
    assert_eq '' "$(omvm action list "$copy")" 'initial active actions'
    if omvm action cancel "$copy" missing >"$scratch/action-missing" 2>&1; then
        fail 'action cancel succeeded for a missing ID'
    fi
    for i in 1 2 3 4; do
        name=lifecycle-job
        if [[ $i == 1 ]]; then name=lifecycle-job-alt; fi
        on "$copy" -- timeout --preserve-status 20 omvm-action "$name" hold "slot-$i" </dev/null &
        jobs+=("$!")
    done
    for i in 1 2 3 4; do wait_for_action_job "slot-$i"; done
    rows=$(omvm action list "$copy")
    awk -F '\t' '
        NF != 2 || $1 !~ /^[^[:space:]]+$/ || seen[$1]++ { exit 1 }
        $2 == "lifecycle-job" { jobs++ }
        $2 == "lifecycle-job-alt" { alt++ }
        END { if (NR != 4 || jobs != 3 || alt != 1) exit 1 }
    ' <<<"$rows" || fail "expected four distinct ID<TAB>ACTION rows, got: $rows"
    status=0
    actual=$(on "$copy" -- timeout --preserve-status 20 omvm-action id </dev/null) || status=$?
    assert_eq 255 "$status" 'fifth action exit status'
    assert_eq 'omvm-action: too many actions running' "$actual" 'fifth action refusal'
    id=$(awk -F '\t' '$2 == "lifecycle-job-alt" { print $1 }' <<<"$rows")
    omvm action cancel "$copy" "$id"
    status=0
    wait "${jobs[0]}" || status=$?
    assert_eq 130 "$status" 'host cancellation exit status'
    assert_action_gone slot-1
    if omvm action cancel "$copy" "$id" >"$scratch/action-missing" 2>&1; then
        fail 'completed action ID was still cancellable'
    fi

    step 'Use the reopened slot and preserve stdin, stderr, and normal exit status'
    status=0
    actual=$(printf 'first line\n  second line\n' |
        on "$copy" -- timeout --preserve-status 20 omvm-action lifecycle-job finish normal) || status=$?
    assert_eq 37 "$status" 'normal action exit status'
    assert_eq $'first line\n  second line\nhost stderr' "$actual" 'action stdin and merged stderr'
    assert_action_gone normal
    rows=$(omvm action list "$copy")
    assert_eq 3 "$(awk -F '\t' '$2 == "lifecycle-job" { n++ } END { print n+0 }' <<<"$rows")" 'unrelated active actions'
    while IFS=$'\t' read -r id name; do omvm action cancel "$copy" "$id"; done <<<"$rows"
    for i in 2 3 4; do
        status=0
        wait "${jobs[i-1]}" || status=$?
        assert_eq 130 "$status" "action slot $i cancellation exit status"
        assert_action_gone "slot-$i"
    done
    assert_eq '' "$(omvm action list "$copy")" 'active actions after host cancellation'

    step 'Cancel an action with the guest Ctrl-C signal'
    # shellcheck disable=SC2016 # The guest publishes the PID before exec.
    on "$copy" -- timeout --preserve-status 20 sh -ec '
        printf "%s\n" "$$" >/tmp/omvm-action-test.pid
        exec omvm-action lifecycle-job hold interrupt
    ' </dev/null &
    job=$!
    wait_for_action_job interrupt
    # shellcheck disable=SC2016 # The guest reads its own PID file.
    on "$copy" -- sh -ec 'kill -INT "$(cat /tmp/omvm-action-test.pid)"'
    status=0
    wait "$job" || status=$?
    assert_eq 130 "$status" 'guest Ctrl-C exit status'
    assert_action_gone interrupt
    assert_eq '' "$(omvm action list "$copy")" 'active actions after guest Ctrl-C'

    step 'Time out an action using the saved VM setting'
    restart_vm "$copy" --action-timeout 3
    status=0
    # --preserve-status prevents the test watchdog from supplying a synthetic 124.
    on "$copy" -- timeout --preserve-status 20 omvm-action lifecycle-job hold deadline </dev/null || status=$?
    assert_eq 124 "$status" 'action timeout exit status'
    assert_action_gone deadline
    assert_eq '' "$(omvm action list "$copy")" 'active actions after timeout'

    step 'Kill the worker externally and verify EOF cleanup and daemon survival'
    restart_vm "$copy" --action-timeout 0
    (
        status=0
        on "$copy" -- omvm-action lifecycle-job escape crash </dev/null || status=$?
        printf '%s\n' "$status" >"$scratch/crash-ssh-status"
    ) &
    crash_ssh_job=$!
    wait_for_action_job crash daemon
    if [[ $(uname -s) == Linux ]]; then
        # The daemon forks from the action and only replaces FDs 0–2. Any other
        # inherited FD could keep the VM's disks or libkrun sockets alive.
        for fd in /proc/"$(<"$action_pids/crash.daemon.pid")"/fd/*; do
            case ${fd##*/} in
                0|1|2) ;;
                *) fail "unexpected escaped-daemon FD $fd: $(readlink "$fd")" ;;
            esac
        done
    fi
    read -r worker <"$OMVM_HOME/$copy/lease"
    if ! [[ $worker =~ ^[1-9][0-9]*$ ]] || ((worker <= 1)); then fail "invalid worker PID: $worker"; fi
    kill -KILL "$worker"
    # Check before deleting the VM so only the lost worker can trigger cleanup.
    poll test -s "$scratch/crash-ssh-status" || fail 'SSH did not disconnect promptly after worker SIGKILL'
    wait "$crash_ssh_job"
    unset crash_ssh_job
    assert_eq 255 "$(<"$scratch/crash-ssh-status")" 'SSH status after worker SIGKILL'
    assert_action_gone crash
    omvm delete "$copy" -f
    [[ ! -e $OMVM_HOME/$copy ]] || fail 'VM state survived delete -f'
    action_process_alive "$action_pids/crash.daemon.pid" || fail 'escaped daemon died after worker SIGKILL and delete -f'

    step 'Force-delete a running VM without waiting for the action monitor'
    omvm create "$copy" --no-image --actions "${small_vm[@]}"
    start_action_for_shutdown delete
    monitor=$(<"$action_pids/delete.monitor.pid")
    # Pause cleanup so the test does not need to race the monitor's grace period.
    kill -STOP "$monitor"
    HOME="$scratch/home" python3 - "$bin" "$copy" <<'PYTHON'
import subprocess
import sys

try:
    subprocess.run([sys.argv[1], "delete", sys.argv[2], "-f"], check=True, timeout=15)
except subprocess.TimeoutExpired:
    sys.exit("FAIL: delete -f waited for the paused action monitor")
PYTHON
    [[ ! -e $OMVM_HOME/$copy ]] || fail 'running VM state survived delete -f'
    action_process_alive "$action_pids/delete.monitor.pid" || fail 'delete -f terminated the paused monitor'
    kill -CONT "$monitor"
    assert_action_gone delete
    action_process_alive "$action_pids/delete.daemon.pid" || fail 'escaped daemon died after deleting a running VM'
}
