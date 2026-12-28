#!/usr/bin/env bash
# Requires a working libkrun host and the Rust omvm binary.
# Usage: tests/e2e.sh [GROUP...]; without groups, runs all but docker.
# Check shared fixtures and their users together: cat tests/e2e.sh tests/e2e/*.sh | shellcheck -s bash -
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
groups=(base ssh net network docker image transfer update scripts lifecycle actions)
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
expect_error() {
    local pattern=$1
    shift
    if omvm "$@" 2>"$scratch/error"; then fail "omvm $* unexpectedly succeeded"; fi
    grep -Eq "$pattern" "$scratch/error" || fail "omvm $*: $(cat "$scratch/error")"
}
restart_vm() {
    omvm stop "$1"
    if (( $# > 1 )); then omvm update "$@"; fi
    omvm start "$1"
}
vm=e2e
copy=e2e-copy
# The network group's VMs.
lan_vms=(e2e-n1 e2e-n2 e2e-n3 e2e-n4)
# Keep Unix socket paths short and resolve the /tmp symlink on macOS.
scratch=$(mktemp -d /tmp/omvm-e2e.XXXXXXXX)
scratch=$(cd "$scratch" && pwd -P)
export OMVM_HOME="$scratch/state"
export OMVM_CONFIG_DIR="$scratch/config"

mkdir -p "$scratch/home" "$OMVM_CONFIG_DIR"
tests_dir=$(dirname "$0")
cp -R "$tests_dir/scripts" "$OMVM_CONFIG_DIR/"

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
stop_job() {
    [[ -n $1 ]] || return 0
    kill "$1" 2>/dev/null || true
    wait "$1" 2>/dev/null || true
}
cleanup() {
    local status=0 name file
    if [[ -n ${watchdog_pid:-} ]]; then kill "$watchdog_pid" 2>/dev/null || true; fi
    stop_job "${forward_pid:-}"
    stop_job "${nat_fixture_pid:-}"
    if [[ -n ${crash_ssh_job:-} ]]; then
        kill_below "$crash_ssh_job" "$$"
        stop_job "$crash_ssh_job"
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
check_resize_failure() {
    mkdir -p "$scratch/resize-bin"
    cat >"$scratch/resize-bin/resize2fs" <<'RESIZE'
#!/bin/sh
: > "$1"
exit 42
RESIZE
    chmod +x "$scratch/resize-bin/resize2fs"
    if PATH="$scratch/resize-bin:$PATH" omvm "$@" >"$scratch/resize-error" 2>&1; then
        fail "omvm $* unexpectedly succeeded"
    fi
    grep -q 'resize2fs.*42' "$scratch/resize-error" || fail "wrong resize error: $(cat "$scratch/resize-error")"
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
check_http() {
    guest -- sh -c 'nohup socat TCP4-LISTEN:8080,reuseaddr,fork EXEC:/usr/local/bin/omvm-e2e-http </dev/null >/tmp/omvm-e2e-http.log 2>&1 &'
    assert_eq 'project persisted' "$(get_http "${2:-$http_port}")" "$1"
}
listed_state() { omvm list | awk -F '\t' -v vm="$1" '$1 == vm {print $2}'; }
poll() {
    local attempt
    for attempt in {1..100}; do
        if "$@"; then return; fi
        sleep 0.1
    done
    return 1
}
wait_stopped() {
    local attempt
    for attempt in {1..100}; do
        [[ $(listed_state "$1") == stopped ]] && return 0
        [[ $attempt != 100 ]] || fail "$3"
        sleep "$2"
    done
}
listed_disks() { omvm list | awk -F '\t' -v vm="$1" '$1 == vm {print $5}'; }
listed_settings() { omvm list | awk -F '\t' -v vm="$1" '$1 == vm {print $7 FS $8}'; }
listed_networks() { omvm list | awk -F '\t' -v vm="$1" '$1 == vm {print $NF}'; }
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

for group in "${groups[@]}"; do
    [[ " ${selected[*]} " == *" $group "* ]] || continue
    # shellcheck source=/dev/null
    source "$tests_dir/e2e/$group.sh"
    "group_$group"
done

if [[ -d $OMVM_HOME/$vm ]]; then
    step 'Remove the shared VM'
    omvm delete "$vm" -f
    [[ $(omvm list) != *"$vm"* ]] || fail 'removed VM is still listed'
fi
printf '\nomvm e2e: PASS %s\n' "${selected[*]}"
