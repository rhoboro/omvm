#!/usr/bin/env bash
# Requires a working libkrun host and the Rust omvm binary.
# Usage: tests/e2e.sh [GROUP...]; without groups, runs all but docker.
set -euo pipefail
export LC_ALL=C

# macOS may strip DYLD_* before entering the script.
if [[ -n ${OMVM_E2E_DYLD_LIBRARY_PATH:-} ]]; then
    export DYLD_LIBRARY_PATH="$OMVM_E2E_DYLD_LIBRARY_PATH"
fi
unset SSH_AUTH_SOCK SSH_AGENT_PID OMVM_SSH_AGENT OMVM_ACTIONS OMVM_DEFAULT_CPU OMVM_DEFAULT_MEM
unset OMVM_NAT_SUBNET

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
steps=0
step() {
    printf '\n==> %s\n' "$*"
    steps=$((steps + 1))
    printf '%s %s\n' "$steps" "$*" >"$scratch/step"
}
# A step that runs longer than this fails instead of hanging the run.
step_limit=300
# Kills the processes below $1, except $2 and those below it.
kill_below() {
    local pid ppid children=()
    while read -r pid ppid; do
        if [[ $ppid == "$1" && $pid != "$2" ]]; then children+=("$pid"); fi
    done < <(ps -A -o pid= -o ppid=)
    for pid in ${children[@]+"${children[@]}"}; do
        kill_below "$pid" "$2"
        kill -KILL "$pid" 2>/dev/null || true
    done
}
# Runs as its own bash, whose $$ is the watchdog: watchdog MAIN STEP_FILE LIMIT.
# The TERM trap waits for the running command, so the watchdog kills what the step runs.
watchdog() {
    local main=$1 file=$2 limit=$3 seen='' current elapsed=0
    while kill -0 "$main" 2>/dev/null; do
        # Not the run's output: a sleep left behind would keep it open.
        sleep 5 >/dev/null 2>&1
        [[ -f $file ]] || continue
        current=$(<"$file")
        if [[ $current != "$seen" ]]; then seen=$current elapsed=0; continue; fi
        elapsed=$((elapsed + 5))
        if ((elapsed >= limit)); then
            printf 'FAIL: step did not finish within %ss: %s\n' "$limit" "${seen#* }" >&2
            kill -TERM "$main"
            kill_below "$main" "$$"
            return
        fi
    done
}
assert_eq() {
    [[ $1 == "$2" ]] || fail "$3: expected '$1', got '$2'"
}

# In the order they run. base needs an empty state directory, so it runs first.
groups=(base ssh net network docker image update scripts lifecycle actions)
selected=("$@")
if (( $# == 0 )); then
    for group in "${groups[@]}"; do [[ $group == docker ]] || selected+=("$group"); done
fi
for group in "${selected[@]}"; do
    [[ " ${groups[*]} " == *" $group "* ]] || fail "unknown group $group; groups: ${groups[*]}"
done

bin=${OMVM_BIN:-omvm}
# Keep omvm away from the user's home.
omvm() { HOME="$scratch/home" command "$bin" "$@"; }
vm=e2e
copy=e2e-copy
# The network group's VMs.
lan_vms=(e2e-n1 e2e-n2 e2e-n3 e2e-n4)
# Keep Unix socket paths short and resolve the /tmp symlink on macOS.
scratch=$(mktemp -d /tmp/omvm-e2e.XXXXXXXX)
scratch=$(cd "$scratch" && pwd -P)
export OMVM_HOME="$scratch/state"
export OMVM_CONFIG_DIR="$scratch/config"
base_img=$OMVM_HOME/.base/base.img
mkdir -p "$scratch/home" "$OMVM_CONFIG_DIR"
cp -R "$(dirname "$0")/../config/scripts" "$OMVM_CONFIG_DIR/"
init="$OMVM_CONFIG_DIR/init.sh"
scripts="$OMVM_CONFIG_DIR/scripts"
# Host actions for the VMs created with --actions; the guest gets their links at boot.
actions="$OMVM_CONFIG_DIR/actions"
mkdir "$actions"
cat >"$actions/context" <<'SCRIPT'
#!/bin/sh
printf '<%s>\n' "$@"
for name in OMVM_VM OMVM_PWD OMVM_UID OMVM_GID OMVM_GIT_ROOT OMVM_GIT_BRANCH OMVM_GIT_HEAD \
    OMVM_GIT_REMOTE OMVM_GIT_REMOTE_URL; do
    printf '%s=%s\n' "$name" "$(printenv "$name")"
done
echo stderr >&2
SCRIPT
printf '#!/bin/sh\n# Usage:\n# Prints stdin.\ncat\n' >"$actions/host-cat"
printf '#!/bin/sh\necho host\n' >"$actions/id"
printf '#!/bin/sh\nsleep 5\n' >"$actions/slow"
printf '#!/bin/sh\necho started\nsleep 3\necho done\n' >"$actions/stream"
# Output without a trailing newline, then the status.
# shellcheck disable=SC2016 # Expanded by the action.
printf '#!/bin/sh\nprintf "exit %%s" "$1"\nexit "$1"\n' >"$actions/exit-status"
chmod +x "$actions"/*
printf 'Include "%s/*/ssh_config"\n' "$OMVM_HOME" >"$scratch/ssh_config"
action_pids="$scratch/home/action-pids"
action_process_alive() {
    local file=$1 pid stat
    [[ -s $file ]] || return 1
    pid=$(<"$file")
    [[ $pid =~ ^[1-9][0-9]*$ ]] && ((pid > 1)) || return 1
    stat=$(ps -ww -p "$pid" -o stat= -o command=) || return 1
    # A zombie is already dead, and a recycled PID need not belong to the fixture.
    if [[ $file == *.monitor.pid && $stat != *' __action_monitor '* ]]; then return 1; fi
    [[ $stat != Z* && $stat == *"$actions/lifecycle-job"* ]]
}
cleanup() {
    local status=0 name file
    if [[ -n ${watchdog_pid:-} ]]; then kill "$watchdog_pid" 2>/dev/null || true; fi
    if [[ -n ${forward_pid:-} ]]; then
        kill "$forward_pid" 2>/dev/null || true
        wait "$forward_pid" 2>/dev/null || true
    fi
    if [[ -n ${crash_ssh_job:-} ]]; then
        kill_below "$crash_ssh_job" "$$"
        kill "$crash_ssh_job" 2>/dev/null || true
        wait "$crash_ssh_job" 2>/dev/null || true
    fi
    for name in "$vm" "$copy" "${lan_vms[@]}"; do
        if [[ -d $OMVM_HOME/$name ]] && ! omvm delete "$name" -f; then
            printf 'Could not remove test VM %s; state kept at %s\n' "$name" "$scratch" >&2
            status=1
        fi
    done
    for file in "$action_pids"/*.pid; do
        if action_process_alive "$file"; then kill -KILL "$(<"$file")" 2>/dev/null || true; fi
    done
    [[ $status != 0 ]] || rm -rf -- "$scratch"
    if [[ -n ${SSH_AGENT_PID:-} ]]; then ssh-agent -k >/dev/null; fi
    return "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export -f watchdog kill_below
bash -c 'watchdog "$@"' watchdog "$$" "$scratch/step" "$step_limit" &
watchdog_pid=$!

eval "$(ssh-agent -s)" >/dev/null
ssh-keygen -q -t ed25519 -N '' -f "$scratch/client-key"
ssh-add -q "$scratch/client-key"

# Copies directory $1 to $2, sharing blocks where the filesystem allows it.
clone_dir() {
    if [[ $(uname) == Darwin ]]; then cp -ac "$1" "$2"; else cp -a --reflink=auto --sparse=always "$1" "$2"; fi
}
# Skips building the base unless base runs.
if [[ -n ${OMVM_E2E_BASE:-} && " ${selected[*]} " != *' base '* ]]; then
    mkdir -m 700 "$OMVM_HOME"
    clone_dir "$OMVM_E2E_BASE" "$OMVM_HOME/.base"
fi

quote() {
    local arg escaped="'\\''"
    for arg; do printf "'%s' " "${arg//\'/$escaped}"; done
}
# Runs a command in VM $1 through the generated SSH config: on NAME [-w DIR] -- COMMAND...
on() {
    local name=$1 dir=/home/ubuntu/app
    shift
    if [[ $1 == -w ]]; then dir=$2; shift 2; fi
    if [[ $1 == -- ]]; then shift; fi
    ssh -F "$scratch/ssh_config" -o BatchMode=yes -o ConnectTimeout=5 -o GlobalKnownHostsFile=/dev/null \
        "$name.omvm" "mkdir -p $(quote "$dir")&& cd $(quote "$dir")&& export SSH_AUTH_SOCK=/run/ssh-agent.sock && exec $(quote "$@")"
}
guest() { on "$vm" "$@"; }
# Skips apt when the packages are installed, as in OMVM_E2E_IMAGE.
# shellcheck disable=SC2016 # The guest expands the arguments.
guest_apt() {
    guest -- sh -ec '[ "$(dpkg-query -W -f "\${db:Status-Status}\n" "$@" 2>/dev/null | grep -cx installed)" = $# ] ||
        { sudo apt-get update -q; sudo apt-get install -y -q --no-install-recommends "$@"; }' _ "$@" >/dev/null
}
free_port() {
    python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}
free_udp_port() {
    python3 - <<'PY'
import socket

for _ in range(10):
    with socket.socket() as tcp:
        tcp.bind(("127.0.0.1", 0))
        addr = tcp.getsockname()
        if addr[1] == 65535:
            continue
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp, \
             socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as adjacent:
            try:
                udp.bind(addr)
                adjacent.bind((addr[0], addr[1] + 1))
            except OSError:
                continue
        print(addr[1])
        break
else:
    raise SystemExit("no free UDP test port pair")
PY
}
http_port=${OMVM_E2E_HTTP_PORT:-$(free_udp_port)}
moved_http_port=${OMVM_E2E_MOVED_HTTP_PORT:-$(free_port)}
[[ $moved_http_port != "$http_port" ]] || fail 'HTTP test ports must differ'
serve_http() {
    guest -- sh -c 'nohup socat TCP4-LISTEN:8080,reuseaddr,fork EXEC:/usr/local/bin/omvm-e2e-http </dev/null >/tmp/omvm-e2e-http.log 2>&1 &'
}
get_http() {
    local attempt
    for attempt in {1..10}; do
        if curl --noproxy '*' -fs --max-time 3 "http://127.0.0.1:$1/persist"; then
            return
        fi
        [[ $attempt != 10 ]] || fail "forwarded HTTP port $1 did not answer"
        sleep 1
    done
}
check_data() {
    assert_eq 'project persisted' "$(guest -- cat persist)" 'project disk data'
    assert_eq 'root persisted' "$(guest -- cat /etc/omvm-e2e)" 'root overlay data'
}
disk_kib() { guest -- df -k /storage | awk 'NR==2 {print $2}'; }
args=('two words' '' $'tabs\tand\nnewlines' $'quotes: \' "$HOME" `echo no` * ; -x')
small_vm=(--mem 256M --disk 1 --overlay 1)
shared_mem=512
if [[ " ${selected[*]} " == *' docker '* ]]; then shared_mem=1536; fi

# Creates the VM that most groups share, once; the groups leave it running.
need_vm() {
    [[ ! -d $OMVM_HOME/$vm ]] || return 0
    step 'Create the shared VM'
    local image=() udp=()
    if [[ -n ${OMVM_E2E_IMAGE:-} ]]; then
        mkdir -p "$OMVM_HOME/.images"
        clone_dir "$OMVM_E2E_IMAGE" "$OMVM_HOME/.images/e2e-tools"
        image=(--image e2e-tools)
    fi
    if [[ " ${selected[*]} " == *' net '* ]]; then udp=(-p "$http_port-$((http_port + 1)):5353-5354/udp"); fi
    omvm create "$vm" ${image[@]+"${image[@]}"} --ssh-agent --actions --mem "${shared_mem}M" --disk 1 --overlay 2 -p "$http_port:8080" ${udp[@]+"${udp[@]}"}
    # The image group expects no other images.
    if [[ -n ${OMVM_E2E_IMAGE:-} ]]; then omvm image delete e2e-tools; fi
    guest -- sh -c 'printf "project persisted\n" > persist; printf "root persisted\n" | sudo tee /etc/omvm-e2e >/dev/null'
    guest -- sh -c 'sudo tee /usr/local/bin/omvm-e2e-http >/dev/null && sudo chmod 755 /usr/local/bin/omvm-e2e-http' <<'HTTP'
#!/bin/sh
cr=$(printf '\r')
while IFS= read -r line && [ "$line" != "$cr" ]; do :; done
body=$(cat /home/ubuntu/app/persist)
printf 'HTTP/1.1 200 OK\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "${#body}" "$body"
HTTP
    host_key=$(guest -- sudo ssh-keygen -y -f /run/omvm/ssh_host_ed25519_key)
}

group_base() {
    step 'Build the base with omvm init and create a VM from it'
    [[ ! -e $base_img ]] || fail 'base exists before omvm init'
    omvm init
    [[ -f $base_img && -z $(find "$OMVM_HOME" -maxdepth 1 -name '.staging-*') ]] || fail 'omvm init'
    [[ -z $(find "$OMVM_HOME/.base" -maxdepth 1 -name 'nat.*') ]] || fail 'omvm init left NAT files in the base'
    if ! omvm create "$copy" "${small_vm[@]}" 2>"$scratch/create"; then
        fail "$(cat "$scratch/create")"
    fi
    if grep -q 'Building the Ubuntu' "$scratch/create"; then fail 'create built the base again'; fi
    grep -q 'Ubuntu base: base-files-.* openssh-server-.* socat-.* (run omvm init to update)' "$scratch/create" ||
        fail 'create did not show the base versions'
    if grep -q 'running init.sh' "$scratch/create"; then fail 'missing init.sh ran over SSH'; fi
    [[ -f $OMVM_HOME/$copy/provisioned ]] || fail 'create did not record provisioning'
    omvm delete "$copy" -f
}

group_ssh() {
    step 'Reject SSH agent settings without a usable agent'
    ssh-add -q -D
    if omvm create "$copy" --ssh-agent 2>"$scratch/empty-agent"; then fail 'create accepted an empty agent'; fi
    grep -q 'SSH agent has no usable keys' "$scratch/empty-agent"
    # shellcheck disable=SC2030 # Only for this command.
    if (export OMVM_SSH_AGENT=1; omvm create "$copy" 2>"$scratch/empty-agent"); then
        fail 'OMVM_SSH_AGENT accepted an empty agent'
    fi
    grep -q 'SSH agent has no usable keys' "$scratch/empty-agent"
    if omvm create "$copy" --ssh-agent --no-ssh-agent 2>"$scratch/agent-flags"; then
        fail 'create accepted --ssh-agent with --no-ssh-agent'
    fi
    grep -q 'cannot be used together' "$scratch/agent-flags"
    # shellcheck disable=SC2031 # Only for this command.
    if (export OMVM_SSH_AGENT=yes; omvm create "$copy" 2>/dev/null); then fail 'create accepted an invalid OMVM_SSH_AGENT'; fi
    ssh-add -q "$scratch/client-key"

    need_vm
    step 'Check the working directory, quoting, and exit status'
    assert_eq /home/ubuntu/app "$(guest -- pwd)" 'default working directory'
    assert_eq ubuntu "$(guest -- id -un)" 'login user'
    guest -- sh -c '! command -v mise' || fail 'mise must not be installed by default'
    guest -- sh -ec 'dpkg -s openssh-server >/dev/null && command -v ssh && command -v sftp'
    assert_eq 0:42 "$(guest -- stat -c '%u:%g' /etc/shadow)" 'shadow ownership'
    guest -- sh -ec 'test -L /usr/bin/tee; printf "%s\n" ok | /usr/bin/tee >/dev/null'
    assert_eq ok "$(printf ok | guest -- cat /dev/stdin)" '/dev/stdin'
    assert_eq '666 666' "$(guest -- stat -c %a /dev/fuse /dev/net/tun | xargs)" 'fuse and tun modes'
    guest -- grep -q ' /dev/pts devpts .*gid=5,mode=620' /proc/mounts || fail 'devpts options'
    local status=0 actual
    # shellcheck disable=SC2016 # The guest expands its positional arguments.
    actual=$(guest -- sh -c 'printf "<%s>\n" "$@"; exit 37' _ "${args[@]}") || status=$?
    assert_eq "$(printf '<%s>\n' "${args[@]}")" "$actual" 'guest argv'
    assert_eq 37 "$status" 'guest exit status'

    step 'Forward an SSH agent'
    guest -- sh -ec 'test ! -e /etc/ssh/ssh_host_ed25519_key && test ! -e /home/ubuntu/.ssh/authorized_keys'
    assert_eq "$(ssh-add -L)" "$(guest -- ssh-add -L)" 'forwarded agent key'
    assert_eq "$(ssh-add -L)" "$(guest -- env SSH_AUTH_SOCK=/run/ssh-agent.sock ssh-add -L)" 'fixed agent socket'
    # shellcheck disable=SC2016 # The guest expands the variable.
    assert_eq /run/ssh-agent.sock "$(printf '%s\n' 'echo "$SSH_AUTH_SOCK"' | omvm ssh "$vm")" 'agent socket in sessions'
    assert_eq C.UTF-8 "$(guest -- printenv LANG)" 'UTF-8 locale in sessions'
    ssh-add -L | guest -- sh -ec 'cat > /tmp/e2e-key.pub; ssh-add -T /tmp/e2e-key.pub'

    step 'Keep the host key and the fixed agent socket after a reboot from ProxyCommand without session forwarding'
    omvm stop "$vm"
    # Editors run ProxyCommand without the user's OMVM_CONFIG_DIR.
    (unset OMVM_CONFIG_DIR; omvm ssh "$vm" </dev/null)
    printf 'omvm-e2e-pin %s\n' "$host_key" >"$scratch/known_hosts"
    local response
    response=$(ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=5 \
        -o IdentityFile="$OMVM_HOME/$vm/id_ed25519" -o IdentityAgent=none \
        -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$scratch/known_hosts" \
        -o GlobalKnownHostsFile=/dev/null -o HostKeyAlias=omvm-e2e-pin \
        -o ProxyCommand="$(command -v "$bin") __proxy $OMVM_HOME $OMVM_CONFIG_DIR $vm" \
        ubuntu@omvm-e2e-pin 'SSH_AUTH_SOCK=/run/ssh-agent.sock ssh-add -L')
    assert_eq "$(ssh-add -L)" "$response" 'fixed agent socket after reboot without session forwarding'
    assert_eq host "$(guest -- omvm-action id </dev/null)" 'actions after a reboot from ProxyCommand'

    step 'Write the invoked link, not its versioned target, to ssh_config'
    local linked_bin
    linked_bin=$(command -v "$bin")
    [[ $linked_bin == /* ]] || linked_bin="$PWD/$linked_bin"
    mkdir "$scratch/linked-bin"
    ln -s "$linked_bin" "$scratch/linked-bin/omvm"
    omvm stop "$vm"
    PATH="$scratch/linked-bin:$PATH" HOME="$scratch/home" command omvm start "$vm"
    grep -qF "ProxyCommand \"$scratch/linked-bin/omvm\" __proxy" "$OMVM_HOME/$vm/ssh_config" ||
        fail "ssh_config does not run $scratch/linked-bin/omvm: $(grep ProxyCommand "$OMVM_HOME/$vm/ssh_config")"

    step 'Copy files and directories between the host and the guest'
    mkdir -p "$scratch/up/sub"
    printf 'uploaded\n' >"$scratch/up/sub/a b.txt"
    omvm cp "$scratch/up" "$vm:/home/ubuntu/app/copied"
    assert_eq uploaded "$(guest -- cat 'copied/sub/a b.txt')" 'uploaded file'
    omvm cp "$vm:/home/ubuntu/app/copied" "$scratch/down"
    assert_eq uploaded "$(cat "$scratch/down/sub/a b.txt")" 'downloaded file'
    if omvm cp "$scratch/up" "$scratch/other" 2>/dev/null; then fail 'cp accepted two host paths'; fi
    if omvm cp "$scratch/up" "$vm:copied" 2>/dev/null; then fail 'cp accepted a relative guest path'; fi

    step 'Print the SSH URL'
    assert_eq "ssh://$vm.omvm" "$(omvm url "$vm")" 'SSH URL'
}

group_net() {
    need_vm
    step 'Serve HTTP over the mapped port'
    guest -- ip -4 addr show dev eth0 | grep -F 'inet 10.0.2.15/24 '
    serve_http
    assert_eq 'project persisted' "$(get_http "$http_port")" 'forwarded HTTP'

    step 'Exchange UDP datagrams on both ports in a range'
    # Each guest port returns a distinct reply to detect incorrect pairing. socat exits
    # without replying if echo exits before socat writes the datagram to it, so restart it.
    guest -- sh -c '
        nohup sh -c "while :; do socat UDP4-RECVFROM:5353,reuseaddr \"SYSTEM:echo first\"; done" </dev/null >/tmp/omvm-e2e-udp-first.log 2>&1 &
        nohup sh -c "while :; do socat UDP4-RECVFROM:5354,reuseaddr \"SYSTEM:echo second\"; done" </dev/null >/tmp/omvm-e2e-udp-second.log 2>&1 &
    '
    python3 - "$http_port" <<'PY'
import socket
import sys

for offset, expected in enumerate((b"first\n", b"second\n")):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
        client.settimeout(1)
        client.connect(("127.0.0.1", int(sys.argv[1]) + offset))
        for _ in range(10):
            try:
                client.send(b"omvm UDP")
                reply = client.recv(65535)
            except (ConnectionRefusedError, TimeoutError):
                continue
            if reply != expected:
                raise SystemExit(f"unexpected UDP reply: {reply!r}")
            break
        else:
            raise SystemExit("forwarded UDP port did not answer")
PY
    assert_eq 'project persisted' "$(get_http "$http_port")" 'TCP still forwarded alongside UDP'

    step 'Reject a second VM with the same TCP or UDP host port'
    local mapping
    for mapping in "$http_port:8080" "$http_port:5353/udp"; do
        if omvm create "$copy" --no-image "${small_vm[@]}" -p "$mapping" >"$scratch/port-error" 2>&1; then
            fail "create accepted a host port in use: $mapping"
        fi
        grep -Fi 'address already in use' "$OMVM_HOME/$copy/console.log" ||
            fail "missing port conflict: $(cat "$scratch/port-error")"
        omvm delete "$copy" -f
    done
    assert_eq 'project persisted' "$(get_http "$http_port")" 'existing port after collision'

    step 'Temporarily forward a guest loopback-only OAuth callback'
    local bad_port callback_port
    for bad_port in 0 65536 1234:1235; do
        if omvm forward "$vm" "$bad_port" 2>"$scratch/forward-error"; then
            fail "forward accepted invalid port $bad_port"
        fi
        grep -q 'PORT must be between 1 and 65535' "$scratch/forward-error"
    done
    callback_port=$(free_port)
    # shellcheck disable=SC2016 # The guest expands its positional argument.
    guest -- sh -c '
        nohup socat "TCP4-LISTEN:$1,bind=127.0.0.1,reuseaddr,fork" \
            EXEC:/usr/local/bin/omvm-e2e-http </dev/null >/tmp/omvm-e2e-callback.log 2>&1 &
    ' _ "$callback_port"
    HOME="$scratch/home" "$bin" forward "$vm" "$callback_port" &
    forward_pid=$!
    assert_eq 'project persisted' "$(get_http "$callback_port")" 'temporary loopback forwarding'
    if omvm forward "$vm" "$callback_port" 2>"$scratch/forward-error"; then
        fail 'forward accepted a port already in use'
    fi
    grep -Eq 'Address (already )?in use' "$scratch/forward-error"
    kill "$forward_pid"
    wait "$forward_pid" || true
    unset forward_pid
    if curl --noproxy '*' -fs --max-time 3 "http://127.0.0.1:$callback_port/persist"; then
        fail 'temporary forwarding survived command exit'
    fi

    step 'Boot with a different NAT subnet and forward HTTP'
    omvm stop "$vm"
    OMVM_NAT_SUBNET=192.168.240.0/24 omvm start "$vm"
    guest -- ip -4 addr show dev eth0 | grep -F 'inet 192.168.240.15/24 '
    guest -- ip -4 route show default | grep -F 'default via 192.168.240.2 dev eth0'
    guest -- grep -Fx 'nameserver 192.168.240.2' /etc/resolv.conf
    guest -- timeout 10 getent ahostsv4 archive.ubuntu.com
    guest -- sh -ec 'printf "GET /services/forwarder/all HTTP/1.0\r\n\r\n" |
        socat -T5 - TCP4:192.168.240.2:80' | grep -F 'HTTP/1.0 401 Unauthorized'
    serve_http
    assert_eq 'project persisted' "$(get_http "$http_port")" 'forwarded HTTP with custom subnet'
    omvm stop "$vm"
    omvm start "$vm"
    guest -- ip -4 addr show dev eth0 | grep -F 'inet 10.0.2.15/24 '

    step 'Release gvproxy and its forwarded port after a killed worker'
    local worker nat attempt
    worker=$(head -1 "$OMVM_HOME/$vm/lease")
    nat=$(pgrep -P "$worker" -x gvproxy)
    kill -KILL "$worker"
    for attempt in {1..100}; do
        [[ $(lan_state "$vm") == stopped ]] && break
        [[ $attempt != 100 ]] || fail 'worker did not release its lease after SIGKILL'
        sleep 0.05
    done
    omvm start "$vm" || { tail -30 "$OMVM_HOME/$vm/console.log"; fail 'restart after SIGKILL'; }
    for attempt in {1..100}; do
        [[ $(ps -o stat= -p "$nat") =~ ^[[:space:]]*[^Z[:space:]] ]] || break
        [[ $attempt != 100 ]] || fail 'gvproxy outlived the worker'
        sleep 0.05
    done
    serve_http
    assert_eq 'project persisted' "$(get_http "$http_port")" 'forwarded port after SIGKILL'

    step 'Remove the UDP range without removing TCP'
    omvm stop "$vm"
    omvm update "$vm" --remove-port "$http_port-$((http_port + 1))/udp"
    omvm start "$vm"
    python3 -c 'import socket, sys
for port in range(int(sys.argv[1]), int(sys.argv[1]) + 2):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.bind(("127.0.0.1", port))' "$http_port"
    serve_http
    assert_eq 'project persisted' "$(get_http "$http_port")" 'TCP after removing UDP'
}

# Serves the VM's name over TCP port 7000 and UDP port 7001 in VM $1.
# shellcheck disable=SC2016 # The guest expands its positional argument.
lan_serve() {
    on "$1" -- sh -c '
        nohup socat TCP4-LISTEN:7000,reuseaddr,fork "SYSTEM:echo $0" </dev/null >/dev/null 2>&1 &
        # Without fork: forked children keep reading the socket and swallow datagrams.
        nohup sh -c "while :; do socat UDP4-RECVFROM:7001,reuseaddr \"SYSTEM:echo $0\"; done" </dev/null >/dev/null 2>&1 &
        sleep 0.2' "$1"
}
# Checks that VM $1 reaches VM $3 over TCP and UDP as $2.
# shellcheck disable=SC2016 # The guest expands its positional argument.
lan_reach() {
    assert_eq "$3" "$(on "$1" -- socat -T3 - "TCP4:$2:7000" </dev/null)" "TCP from $1 to $2"
    # One datagram per try: a socat client also sends an empty one at EOF. The server
    # restarts after each datagram, so a try can still meet a closed port.
    assert_eq "$3" "$(on "$1" -- bash -c '
        for _ in 1 2 3; do
            exec 3<>"/dev/udp/$0/7001" && echo x >&3 && timeout 2 head -n1 <&3 && break
        done' "$2")" "UDP from $1 to $2"
}
# The names VM $1 has for address $2 in /etc/hosts.
# shellcheck disable=SC2016 # For awk.
lan_names() { on "$1" -- awk -v ip="$2" '$1 == ip { $1 = ""; print substr($0, 2) }' /etc/hosts; }
lan_ip() { omvm network inspect "$1" | awk -v vm="$2" '$1 == vm { print $2 }'; }
lan_state() { omvm list | awk -v vm="$1" '$1 == vm { print $2 }'; }

group_network() {
    local n1=${lan_vms[0]} n2=${lan_vms[1]} n3=${lan_vms[2]} n4=${lan_vms[3]} ssh_port mtu old new status=0
    step 'Create networks and reject invalid ones'
    assert_eq 'lan-a: 172.16.0.0/24' "$(omvm network create lan-a)" 'automatic subnet'
    assert_eq 'lan-b: 192.168.77.0/24' "$(omvm network create lan-b --subnet 192.168.77.0/24)" 'given subnet'
    for bad in 'bad_name' 'LAN-A' 'x --subnet 10.0.2.0/24' 'x --subnet 192.168.77.128/25' 'x --subnet 8.8.8.0/24'; do
        # shellcheck disable=SC2086 # One argument per word.
        if omvm network create $bad 2>/dev/null; then fail "network create accepted $bad"; fi
    done
    assert_eq "$(printf 'NAME\tSUBNET\nlan-a\t172.16.0.0/24\nlan-b\t192.168.77.0/24')" "$(omvm network list)" 'network list'
    if omvm create "$n1" --network nope "${small_vm[@]}" 2>/dev/null; then fail 'create accepted a missing network'; fi
    [[ ! -e $OMVM_HOME/$n1 ]] || fail 'create saved a VM for a missing network'

    step 'Connect three VMs on one network by name over TCP and UDP'
    ssh_port=$(free_port)
    omvm create "$n1" --no-image "${small_vm[@]}" --network lan-a --network lan-b -p "$ssh_port:22"
    omvm create "$n2" --no-image "${small_vm[@]}" --network lan-a
    omvm create "$n3" --no-image "${small_vm[@]}" --network lan-a
    assert_eq lan-a,lan-b "$(omvm list | awk -v vm="$n1" '$1 == vm { print $NF }')" 'NETWORKS column'
    assert_eq "$n1.lan-a.omvm $n1.omvm" "$(lan_names "$n2" "$(lan_ip lan-a "$n1")")" "names of $n1 in $n2"
    assert_eq "$n3.lan-a.omvm $n3.omvm" "$(lan_names "$n1" "$(lan_ip lan-a "$n3")")" "names of $n3 in $n1"
    for name in "$n1" "$n2" "$n3"; do lan_serve "$name"; done
    lan_reach "$n2" "$n1.omvm" "$n1"
    lan_reach "$n3" "$n2.lan-a.omvm" "$n2"
    lan_reach "$n1" "$n3.omvm" "$n3"

    step 'Carry IPv4 datagrams of the full MTU unfragmented'
    mtu=$(on "$n1" -- cat /sys/class/net/eth0/mtu)
    assert_eq "$mtu $mtu" "$(on "$n1" -- cat /sys/class/net/eth1/mtu /sys/class/net/eth2/mtu | paste -sd' ' -)" 'MTU of the private NICs'
    on "$n1" -- sh -c 'nohup socat -u -b 65536 UDP4-RECV:7002 OPEN:/tmp/big,creat,trunc </dev/null >/dev/null 2>&1 & sleep 0.2'
    # With path MTU discovery on, a datagram larger than the MTU fails instead of fragmenting.
    # shellcheck disable=SC2016 # The guest expands its positional arguments.
    on "$n2" -- sh -c 'head -c "$1" /dev/zero >/tmp/big && socat -u -b 65536 OPEN:/tmp/big "UDP4-SENDTO:$0:7002,ip-mtu-discover=2"' \
        "$n1.omvm" $((mtu - 28))
    # shellcheck disable=SC2016 # The guest expands its positional argument.
    assert_eq $((mtu - 28)) "$(on "$n1" -- sh -c 'for _ in 1 2 3 4 5 6 7 8 9 10; do [ "$(wc -c </tmp/big)" = "$0" ] && break; sleep 0.2; done; wc -c </tmp/big' $((mtu - 28)))" \
        'an IPv4 datagram of the full MTU'
    on "$n1" -- ip -4 route show default | grep -F 'default via 10.0.2.2 dev eth0' || fail 'default route'
    assert_eq 'nameserver 10.0.2.2' "$(on "$n1" -- cat /etc/resolv.conf)" 'resolv.conf'

    step 'Serve SSH on the NAT and vsock, not on the private networks'
    if on "$n2" -- socat -T3 /dev/null "TCP4:$n1.omvm:22" 2>/dev/null; then fail 'sshd answered on a private network'; fi
    ssh -F /dev/null -o BatchMode=yes -o ConnectTimeout=5 -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null -o IdentityFile="$OMVM_HOME/$n1/id_ed25519" -o IdentitiesOnly=yes \
        -p "$ssh_port" ubuntu@127.0.0.1 true 2>/dev/null || fail 'sshd did not answer through -p HOST:22'

    step 'Add a VM on another network to running guests, keeping other lines'
    on "$n1" -- sh -c 'echo "10.9.9.9 keep.example" | sudo tee -a /etc/hosts >/dev/null'
    omvm create "$n4" --no-image "${small_vm[@]}" --network lan-b
    assert_eq "$n4.lan-b.omvm $n4.omvm" "$(lan_names "$n1" "$(lan_ip lan-b "$n4")")" "names of $n4 in $n1"
    assert_eq 'keep.example' "$(lan_names "$n1" 10.9.9.9)" 'unmanaged line'
    if on "$n2" -- getent hosts "$n4.omvm"; then fail "$n2 got a name on a network it is not on"; fi
    lan_serve "$n4"
    lan_reach "$n4" "$n1.omvm" "$n1"
    if on "$n2" -- socat -T3 /dev/null "TCP4:$(lan_ip lan-b "$n4"):7000,connect-timeout=3" 2>/dev/null; then
        fail "$n2 reached a network it is not on"
    fi

    step 'Move a stopped VM to two networks without starting it'
    omvm stop "$n3"
    if omvm update "$n3" --network lan-b -p 7100:80 -p 7100:81 2>/dev/null; then fail 'update accepted a duplicate port'; fi
    assert_eq lan-a "$(omvm list | awk -v vm="$n3" '$1 == vm { print $NF }')" "networks of $n3 after a failed update"
    omvm update "$n3" --network lan-a --network lan-b | grep -F 'networks lan-a,lan-b'
    assert_eq stopped "$(lan_state "$n3")" "$n3 after update"
    assert_eq "$n3.lan-a.omvm" "$(lan_names "$n1" "$(lan_ip lan-a "$n3")")" "ambiguous names of $n3 in $n1"
    assert_eq "$n3.lan-b.omvm" "$(lan_names "$n1" "$(lan_ip lan-b "$n3")")" "second names of $n3 in $n1"
    assert_eq "$n3.lan-b.omvm $n3.omvm" "$(lan_names "$n4" "$(lan_ip lan-b "$n3")")" "names of $n3 in $n4"
    omvm start "$n3"
    assert_eq "$n4.lan-b.omvm $n4.omvm" "$(lan_names "$n3" "$(lan_ip lan-b "$n4")")" "names of $n4 in $n3 after start"
    lan_serve "$n3"
    lan_reach "$n4" "$n3.omvm" "$n3"
    lan_reach "$n1" "$n3.lan-b.omvm" "$n3"

    step 'Follow restarts and survive a killed worker'
    omvm stop "$n1"
    omvm start "$n1"
    lan_serve "$n1"
    lan_reach "$n2" "$n1.omvm" "$n1"
    kill -KILL "$(head -1 "$OMVM_HOME/$n4/lease")"
    lan_reach "$n1" "$n3.lan-b.omvm" "$n3"
    omvm start "$n4"
    lan_serve "$n4"
    lan_reach "$n1" "$n4.omvm" "$n4"

    step 'Report guests whose names could not be updated, and hold the addresses they name'
    on "$n2" -- sudo rm /etc/sudoers.d/90-ubuntu
    old=$(lan_ip lan-a "$n3")
    omvm stop "$n3"
    omvm update "$n3" --no-network >/dev/null 2>"$scratch/lan-update" || status=$?
    [[ $status != 0 ]] || fail 'update succeeded without updating a guest'
    grep -q "not updated in: $n2 " "$scratch/lan-update" || fail "update did not name $n2: $(cat "$scratch/lan-update")"
    assert_eq '' "$(lan_names "$n1" "$old")" "names of $n3 left in $n1"
    # Fails for the same reason.
    omvm update "$n3" --network lan-a >/dev/null 2>&1 || true
    new=$(lan_ip lan-a "$n3")
    [[ -n $new && $new != "$old" ]] || fail "$n3 got $old back while $n2 still named it"
    omvm stop "$n2"
    # ProxyCommand starts it and records the names it wrote at boot.
    omvm ssh "$n2" </dev/null
    assert_eq '' "$(lan_names "$n2" "$old")" "names left in $n2 after a restart"
    assert_eq "$n3.lan-a.omvm $n3.omvm" "$(lan_names "$n2" "$new")" "names of $n3 in $n2 after a restart"
    # Both fail for the same reason, but $n2 no longer names $old.
    omvm update "$n3" --no-network >/dev/null 2>&1 || true
    omvm update "$n3" --network lan-a >/dev/null 2>&1 || true
    assert_eq "$old" "$(lan_ip lan-a "$n3")" "address of $n3 once no guest named it"

    step 'Refuse to start a VM on a network whose names cannot be written'
    # The hosts script locks with flock.
    on "$n4" -- sudo mv /usr/bin/flock /usr/bin/flock.off
    omvm stop "$n4"
    if omvm start "$n4" 2>"$scratch/lan-start"; then fail "$n4 started without its names"; fi
    grep -q 'could not update /etc/hosts' "$scratch/lan-start" || fail "start did not say why: $(cat "$scratch/lan-start")"
    assert_eq stopped "$(lan_state "$n4")" "$n4 after a failed start"

    step 'Delete VMs and networks'
    omvm delete "$n4" -f
    if on "$n1" -- getent hosts "$n4.omvm"; then fail "$n1 kept the names of a deleted VM"; fi
    if omvm network delete lan-b 2>/dev/null; then fail 'deleted a network with VMs'; fi
    # First the guest without sudo, which no update can reach.
    omvm delete "$n2" -f

    step 'Save no VM when its network is full'
    omvm network create lan-c --subnet 192.168.78.0/30 >/dev/null
    omvm stop "$n1"
    omvm update "$n1" --network lan-a --network lan-b --network lan-c >/dev/null
    omvm update "$n3" --network lan-a --network lan-c >/dev/null
    if omvm create "$n4" --no-image "${small_vm[@]}" --network lan-c 2>"$scratch/lan-full"; then fail 'create joined a full network'; fi
    grep -q 'network lan-c has no free address' "$scratch/lan-full" || fail "create did not say why: $(cat "$scratch/lan-full")"
    [[ ! -e $OMVM_HOME/$n4 ]] || fail 'create saved a VM off its network'
    for name in "$n1" "$n3"; do omvm delete "$name" -f; done
    for net in lan-a lan-b lan-c; do omvm network delete "$net"; done
    assert_eq NAME$'\t'SUBNET "$(omvm network list)" 'networks after delete'
}

# The start hook launches dockerd in the background.
# shellcheck disable=SC2016 # The guest expands the variable.
wait_docker() { guest -- sh -c 'for _ in $(seq 1 45); do docker info >/dev/null 2>&1 && exit 0; sleep 1; done; exit 1'; }
compose() { guest -- docker compose -p omvm-e2e -f omvm-e2e.compose.yaml "$@"; }
group_docker() {
    need_vm
    step 'Run and remove a Compose project, leaving data in a named volume'
    if guest -- test -x /usr/bin/docker; then wait_docker; else omvm run "$vm" docker; fi
    guest_apt busybox-static
    guest -- sh -c 'tar -cf - -C /usr/bin --transform s/^busybox$/busybox.static/ busybox | docker import - omvm-e2e:local'
    guest -- sh -c 'cat > omvm-e2e.compose.yaml' <<'YAML'
services:
  check:
    image: omvm-e2e:local
    entrypoint: ["/busybox.static", "sh", "-ec"]
    command:
      - |
        /busybox.static ip -4 addr show dev eth0 | /busybox.static grep -q 'inet '
        test "$$(/busybox.static cat /app/persist)" = 'project persisted'
        echo 'volume persisted' > /data/persist
    volumes:
      - /home/ubuntu/app:/app:ro
      - data:/data
volumes:
  data: {}
YAML
    compose up --pull never --exit-code-from check
    compose down

    step 'Exec into a running container in its working directory'
    guest -- docker run -d --name omvm-e2e-exec -w /app -v /home/ubuntu/app:/app:ro \
        omvm-e2e:local /busybox.static sleep 300 >/dev/null
    assert_eq 'project persisted' "$(guest -- docker exec omvm-e2e-exec /busybox.static cat persist)" 'docker exec'
    guest -- docker rm -f omvm-e2e-exec >/dev/null

    step 'Start Docker again on start and keep the named volume'
    omvm stop "$vm"
    omvm start "$vm"
    wait_docker
    local response
    response=$(guest -- docker run --rm -v omvm-e2e_data:/data omvm-e2e:local /busybox.static cat /data/persist)
    assert_eq 'volume persisted' "$response" 'named volume after Compose down and a restart'
}

group_image() {
    need_vm
    step 'Block overlay writes until the host sends a newline, disconnects, or is killed'
    python3 - "$OMVM_HOME/$vm/freeze.sock" ssh -n -F "$scratch/ssh_config" -o BatchMode=yes "$vm.omvm" 'echo > /home/ubuntu/freeze-test' <<'PY'
import socket, subprocess, sys

socket_path, write = sys.argv[1], sys.argv[2:]

def blocked_write():
    """Starts a guest write and checks that the frozen disk holds it."""
    writer = subprocess.Popen(write)
    try:
        writer.wait(2)
        sys.exit("wrote to a frozen disk")
    except subprocess.TimeoutExpired:
        return writer

for disconnect in (False, True):
    with socket.socket(socket.AF_UNIX) as freeze:
        freeze.settimeout(15)
        freeze.connect(socket_path)
        reply = freeze.makefile("rb")
        assert reply.readline() == b"frozen\n"
        writer = blocked_write()
        if disconnect:
            reply.close()
        else:
            freeze.sendall(b"\n")
            assert reply.readline() == b"thawed\n"
    assert writer.wait(15) == 0

# omvm image create killed while the disk is frozen: the kernel closes its connection.
holder = subprocess.Popen([sys.executable, "-c", """
import socket, sys, time
freeze = socket.socket(socket.AF_UNIX)
freeze.settimeout(15)
freeze.connect(sys.argv[1])
assert freeze.makefile("rb").readline() == b"frozen\\n"
print("frozen", flush=True)
time.sleep(60)
""", socket_path], stdout=subprocess.PIPE)
assert holder.stdout.readline() == b"frozen\n"
writer = blocked_write()
holder.kill()
holder.wait()
assert writer.wait(15) == 0
PY
    guest -- rm /home/ubuntu/freeze-test

    step 'Save an image of the running VM and create a provisioned VM from it'
    # Not synced: freezing the disk writes it out.
    guest -- sh -c 'printf "unsynced persisted\n" > unsynced'
    omvm image create "$vm" e2e-base
    guest -- touch after-image
    assert_eq e2e-base "$(omvm image list)" 'image list'

    step 'Discard a failed overlay resize without publishing a VM or changing the image'
    local source_before
    source_before=$(cksum <"$OMVM_HOME/.images/e2e-base/overlay.img")
    mkdir "$scratch/image-resize-bin"
    cat >"$scratch/image-resize-bin/resize2fs" <<'RESIZE'
#!/bin/sh
: > "$1"
exit 42
RESIZE
    chmod +x "$scratch/image-resize-bin/resize2fs"
    if PATH="$scratch/image-resize-bin:$PATH" omvm create "$copy" --image e2e-base \
        --mem "${shared_mem}M" --disk 1 --overlay 3 >"$scratch/image-resize-error" 2>&1; then
        fail 'create with a failed overlay resize unexpectedly succeeded'
    fi
    grep -q 'resize2fs.*42' "$scratch/image-resize-error" || fail "wrong resize error: $(cat "$scratch/image-resize-error")"
    [[ ! -e $OMVM_HOME/$copy ]] || fail 'failed resize published a VM'

    step 'Retry creation with a larger overlay'
    if ! omvm create "$copy" --image e2e-base --mem "${shared_mem}M" --disk 1 --overlay 3 2>"$scratch/copy-create"; then
        cat "$scratch/copy-create" >&2
        fail 'create from image'
    fi
    assert_eq '1/3' "$(omvm list | awk -F '\t' -v vm="$copy" '$1 == vm {print $5}')" 'image VM disk sizes'
    if grep -q 'running init.sh' "$scratch/copy-create"; then fail 'image VM was provisioned again'; fi
    if grep -q 'Building the Ubuntu' "$scratch/copy-create"; then fail 'the base was built again'; fi
    if grep -q 'Ubuntu base:' "$scratch/copy-create"; then fail 'create from an image showed the base versions'; fi
    assert_eq 'root persisted' "$(on "$copy" -- cat /etc/omvm-e2e)" 'image root overlay'
    assert_eq 'project persisted' "$(on "$copy" -- cat persist)" 'image project directory'
    assert_eq 'unsynced persisted' "$(on "$copy" -- cat unsynced)" 'image of a running VM'
    on "$copy" -- test ! -e after-image
    [[ $(on "$copy" -- sudo ssh-keygen -y -f /run/omvm/ssh_host_ed25519_key) != "$host_key" ]] ||
        fail 'image VM reused the source host key'
    # Shrink from a 3 GiB image: OMVM_E2E_IMAGE fills more than 1 GiB.
    omvm image create "$copy" e2e-large
    omvm delete "$copy" -f
    omvm create "$copy" --image e2e-large --mem "${shared_mem}M" --disk 1 --overlay 2
    assert_eq '1/2' "$(omvm list | awk -F '\t' -v vm="$copy" '$1 == vm {print $5}')" 'shrunk image VM disk sizes'
    assert_eq 'unsynced persisted' "$(on "$copy" -- cat unsynced)" 'data on shrunk overlay'
    omvm delete "$copy" -f
    omvm image delete e2e-large
    assert_eq "$source_before" "$(cksum <"$OMVM_HOME/.images/e2e-base/overlay.img")" 'image overlay unchanged'
    omvm image delete e2e-base
    assert_eq '' "$(omvm image list)" 'removed image'
    omvm stop "$vm"
    omvm image create "$vm" e2e-base
    assert_eq e2e-base "$(omvm image delete --all)" 'deleted all images'
    assert_eq '' "$(omvm image list)" 'no images after delete --all'

    step 'Create from the default image unless told otherwise'
    omvm image create "$vm" default
    OMVM_SSH_AGENT=1 OMVM_ACTIONS=1 omvm create "$copy" --mem "${shared_mem}M" --disk 1 2>"$scratch/default-create"
    grep -q 'Using image default' "$scratch/default-create" || fail 'create did not show the default image'
    assert_eq '1/2' "$(omvm list | awk -F '\t' -v vm="$copy" '$1 == vm {print $5}')" 'default image disk sizes'
    assert_eq 'root persisted' "$(on "$copy" -- cat /etc/omvm-e2e)" 'default image root overlay'
    assert_eq "$(ssh-add -L)" "$(on "$copy" -- ssh-add -L)" 'agent enabled by OMVM_SSH_AGENT'
    on "$copy" -- test -x /run/omvm/bin/omvm-action
    omvm delete "$copy" -f
    OMVM_SSH_AGENT=1 OMVM_ACTIONS=1 omvm create "$copy" --no-ssh-agent --no-actions --no-image "${small_vm[@]}" 2>"$scratch/no-image-create"
    if grep -q 'Using image' "$scratch/no-image-create"; then fail '--no-image used a image'; fi
    on "$copy" -- test ! -e /etc/omvm-e2e
    on "$copy" -- test ! -S /run/ssh-agent.sock
    on "$copy" -- test ! -e /run/omvm/bin
    omvm delete "$copy" -f
    if omvm create "$copy" --image default --no-image 2>/dev/null; then fail 'create accepted --image with --no-image'; fi
    mv "$OMVM_HOME/.images/default/overlay.img" "$scratch/overlay.img"
    if omvm create "$copy" 2>/dev/null; then fail 'create accepted a broken default image'; fi
    [[ ! -e $OMVM_HOME/$copy ]] || fail 'a VM was created from a broken default image'
    omvm image delete default
    assert_eq '' "$(omvm image list)" 'removed image'
    omvm start "$vm"
}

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
    assert_eq $'off\toff' "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $7 FS $8}')" 'listed settings'
    (unset SSH_AUTH_SOCK; omvm start "$vm")
    guest -- sh -ec 'test ! -e /run/ssh-agent.sock; test ! -e /run/omvm/bin'
    [[ ! -e $OMVM_HOME/$vm/action.sock ]] || fail 'host action socket exists after --no-actions'
    omvm stop "$vm"
    omvm update "$vm" --ssh-agent --actions
    assert_eq $'on\ton' "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $7 FS $8}')" 'listed settings'
    if (unset SSH_AUTH_SOCK; omvm start "$vm" 2>"$scratch/agent-start"); then fail 'start accepted a missing agent'; fi
    grep -q 'SSH agent has no usable keys' "$scratch/agent-start"
    omvm start "$vm"
    assert_eq "$(ssh-add -L)" "$(guest -- ssh-add -L)" 'agent keys after update --ssh-agent'
    assert_eq restored "$(guest -- sh -c 'printf restored | omvm-action host-cat')" 'host action after update --actions'

    step 'Shrink storage, grow the overlay, and read the existing files'
    assert_eq "$vm" "$(omvm stop --all)" 'stopped all running VMs'
    assert_eq stopped "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $2}')" 'stopped VM'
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
    assert_eq '1/3' "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $5}')" 'resized disk sizes'
    assert_eq "$config" "$(cat "$OMVM_HOME/$vm/config")" 'disk-only update kept CPU and RAM config'
    omvm start "$vm"
    disk_after_shrink=$(disk_kib)
    (( disk_after_shrink < disk_after )) || fail 'guest storage filesystem did not shrink'
    check_data
}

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
    printf '%s\n' 'sleep 300 </dev/null >/dev/null 2>&1 &' 'printf "<%s>" "$@"' 'exit 7' >"$scripts/daemon.sh"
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

group_lifecycle() {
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
    # An available host agent must not be connected after reopening either.
    omvm start "$copy"
    # Start hooks run in the background during boot.
    # shellcheck disable=SC2016 # The guest expands the variable.
    on "$copy" -- sh -ec 'for _ in $(seq 1 50); do test -e /run/no-agent-hook-ran && break; sleep 0.1; done
        test -e /run/no-agent-hook-ran; test -e /home/ubuntu/stop-hook-ran; test ! -S /run/ssh-agent.sock'
    # shellcheck disable=SC2016 # The guest expands the variable.
    printf '%s\n' 'test -z "${SSH_AUTH_SOCK+x}"' | omvm ssh "$copy"
    omvm delete "$copy" -f

    step 'List and delete VMs whose configuration is broken or missing'
    local broken action attempt create_pid start_pid
    for broken in invalid missing; do
        omvm create "$copy" "${small_vm[@]}"
        # A hung guest must not delay deletion.
        on "$copy" -- sh -c 'sudo mkdir -p /etc/omvm/stop.d; printf "#!/bin/sh\nsleep 300\n" | sudo tee /etc/omvm/stop.d/hang >/dev/null; sudo chmod +x /etc/omvm/stop.d/hang'
        if [[ $broken == invalid ]]; then echo invalid >"$OMVM_HOME/$copy/config"; else rm -- "$OMVM_HOME/$copy/config"; fi
        assert_eq $'broken\t?' "$(omvm list | awk -F '\t' -v vm="$copy" '$1 == vm {print $2 FS $3}')" 'broken VM'
        assert_eq running "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $2}')" 'other VM'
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
        for attempt in {1..100}; do
            grep -q 'running init.sh' "$scratch/hung-create" && break
            sleep 0.1
        done
        # shellcheck disable=SC2016 # The guest expands the variable.
        on "$copy" -- sh -c 'for _ in $(seq 1 50); do test -e /tmp/init-started && exit; sleep 0.1; done; exit 1'
        if omvm stop "$copy" 2>"$scratch/stop-error"; then fail 'stop interrupted init.sh without -f'; fi
        grep -q 'init.sh is running' "$scratch/stop-error"
        if omvm image create "$copy" during-init 2>"$scratch/image-error"; then
            fail 'image create saved a VM while init.sh was running'
        fi
        grep -q 'init.sh is running' "$scratch/image-error"
        SECONDS=0
        omvm "$action" "$copy" -f
        (( SECONDS < 15 )) || fail "$action -f took ${SECONDS}s during init.sh"
        if wait "$create_pid"; then fail 'create succeeded although init.sh was interrupted'; fi
        if [[ $action == stop ]]; then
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
    if omvm start "$copy" 2>"$scratch/rescue-error"; then fail 'start accepted a VM in rescue mode'; fi
    grep -q 'in rescue mode' "$scratch/rescue-error"
    assert_eq kept "$(on "$copy" -- cat /rescue/home/ubuntu/kept)" 'file in the rescued system'
    # shellcheck disable=SC2016 # The guest expands the variable.
    on "$copy" -- sh -ec 'touch /home/ubuntu/discarded
        for file in /usr/sbin/sshd /usr/lib/openssh/sshd-session /usr/bin/socat /usr/bin/dash /usr/bin/bash; do sudo cp -a "$file" "/rescue$file"; done
        sudo chroot /rescue /bin/sh -c "dpkg --version >/dev/null && test -c /dev/null && test -d /proc/1"'
    omvm stop "$copy"
    omvm start "$copy"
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

wait_for_action_check() {
    local why=$1 attempt
    shift
    for attempt in {1..100}; do
        if "$@"; then return; fi
        sleep 0.1
    done
    fail "$why"
}
action_process_gone() { ! action_process_alive "$1"; }
assert_action_gone() {
    local tag=$1 role
    for role in leader child monitor; do
        [[ -s $action_pids/$tag.$role.pid ]] || fail "host action process did not report a PID: $tag.$role"
        wait_for_action_check "host action process survived: $tag.$role" action_process_gone "$action_pids/$tag.$role.pid"
    done
}
wait_for_action_job() {
    local tag=$1 role
    shift
    for role in leader child monitor "$@"; do
        wait_for_action_check "host action process did not start: $tag.$role" action_process_alive "$action_pids/$tag.$role.pid"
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
    omvm stop "$copy"
    omvm update "$copy" --action-timeout 3
    omvm start "$copy"
    status=0
    # --preserve-status prevents the test watchdog from supplying a synthetic 124.
    on "$copy" -- timeout --preserve-status 20 omvm-action lifecycle-job hold deadline </dev/null || status=$?
    assert_eq 124 "$status" 'action timeout exit status'
    assert_action_gone deadline
    assert_eq '' "$(omvm action list "$copy")" 'active actions after timeout'

    step 'Kill the worker externally and verify EOF cleanup and daemon survival'
    omvm stop "$copy"
    omvm update "$copy" --action-timeout 0
    omvm start "$copy"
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
    wait_for_action_check 'SSH did not disconnect promptly after worker SIGKILL' test -s "$scratch/crash-ssh-status"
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

for group in "${groups[@]}"; do
    if [[ " ${selected[*]} " == *" $group "* ]]; then "group_$group"; fi
done

if [[ -d $OMVM_HOME/$vm ]]; then
    step 'Remove the shared VM'
    omvm delete "$vm" -f
    [[ $(omvm list) != *"$vm"* ]] || fail 'removed VM is still listed'
fi
printf '\nomvm e2e: PASS %s\n' "${selected[*]}"
