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
groups=(base ssh net docker image update scripts lifecycle)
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
cleanup() {
    local status=0 name
    if [[ -n ${watchdog_pid:-} ]]; then kill "$watchdog_pid" 2>/dev/null || true; fi
    if [[ -n ${forward_pid:-} ]]; then
        kill "$forward_pid" 2>/dev/null || true
        wait "$forward_pid" 2>/dev/null || true
    fi
    for name in "$vm" "$copy"; do
        if [[ -d $OMVM_HOME/$name ]] && ! omvm delete "$name" -f; then
            printf 'Could not remove test VM %s; state kept at %s\n' "$name" "$scratch" >&2
            status=1
        fi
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
http_port=${OMVM_E2E_HTTP_PORT:-$(free_port)}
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
    local image=()
    if [[ -n ${OMVM_E2E_IMAGE:-} ]]; then
        mkdir -p "$OMVM_HOME/.images"
        clone_dir "$OMVM_E2E_IMAGE" "$OMVM_HOME/.images/e2e-tools"
        image=(--image e2e-tools)
    fi
    omvm create "$vm" ${image[@]+"${image[@]}"} --ssh-agent --actions --mem "${shared_mem}M" --disk 1 --overlay 2 -p "$http_port:8080"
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
    serve_http
    assert_eq 'project persisted' "$(get_http "$http_port")" 'forwarded HTTP'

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
    omvm delete "$copy" -f
    omvm create "$copy" --image e2e-base --mem "${shared_mem}M" --disk 1 --overlay 1
    assert_eq '1/1' "$(omvm list | awk -F '\t' -v vm="$copy" '$1 == vm {print $5}')" 'shrunk image VM disk sizes'
    assert_eq 'unsynced persisted' "$(on "$copy" -- cat unsynced)" 'data on shrunk overlay'
    omvm delete "$copy" -f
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
    resources=$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $3 FS $4 FS $5 FS $8}')
    assert_eq $'2\t1024\t2/2\t'"$http_port:8080,$moved_http_port:8081" "$resources" 'updated resources'
    omvm update "$vm" --remove-port "$http_port" --remove-port "$moved_http_port" -p "$moved_http_port:8080"
    assert_eq "$moved_http_port:8080" \
        "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $8}')" 'replaced port mapping'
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

    step 'Turn the SSH agent off and on with update'
    omvm stop "$vm"
    omvm update "$vm" --no-ssh-agent
    assert_eq off "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $7}')" 'listed SSH agent setting'
    (unset SSH_AUTH_SOCK; omvm start "$vm")
    if guest -- test -e /run/ssh-agent.sock; then fail 'agent relay exists after --no-ssh-agent'; fi
    omvm stop "$vm"
    omvm update "$vm" --ssh-agent
    if (unset SSH_AUTH_SOCK; omvm start "$vm" 2>"$scratch/agent-start"); then fail 'start accepted a missing agent'; fi
    grep -q 'SSH agent has no usable keys' "$scratch/agent-start"
    omvm start "$vm"
    assert_eq "$(ssh-add -L)" "$(guest -- ssh-add -L)" 'agent keys after update --ssh-agent'

    step 'Shrink storage, grow the overlay, and read the existing files'
    assert_eq "$vm" "$(omvm stop --all)" 'stopped all running VMs'
    assert_eq stopped "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm {print $2}')" 'stopped VM'
    config=$(cat "$OMVM_HOME/$vm/config")
    omvm update "$vm" --disk 1 --overlay 3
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
    omvm create "$copy" --no-image "${small_vm[@]}"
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
    omvm stop "$copy"
    # A damaged overlay still boots for a rescue.
    dd if=/dev/zero of="$OMVM_HOME/$copy/overlay.img" bs=1024 count=8 conv=notrunc 2>/dev/null
    if omvm start "$copy" 2>/dev/null; then fail 'a VM with a damaged overlay started'; fi
    omvm start "$copy" --rescue
    on "$copy" -- true
    omvm stop "$copy"
    omvm delete "$copy"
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
