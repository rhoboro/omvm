# shellcheck shell=bash
group_ssh() {
    step 'Reject SSH agent settings without a usable agent'
    ssh-add -q -D
    expect_error 'SSH agent has no usable keys' create "$copy" --ssh-agent
    # shellcheck disable=SC2030 # Only for this command.
    (export OMVM_SSH_AGENT=1; expect_error 'SSH agent has no usable keys' create "$copy")
    expect_error 'cannot be used together' create "$copy" --ssh-agent --no-ssh-agent
    # shellcheck disable=SC2031 # Only for this command.
    if (export OMVM_SSH_AGENT=yes; omvm create "$copy" 2>/dev/null); then fail 'create accepted an invalid OMVM_SSH_AGENT'; fi
    ssh-add -q "$scratch/client-key"

    need_vm
    step 'Show guest resource usage'
    local stats name_line="name     $vm"
    stats=$(omvm stats "$vm" --interval 1 --count 2)
    assert_eq 2 "$(grep -Fxc "$name_line" <<<"$stats")" 'stats VM name'
    assert_eq 2 "$(grep -c '^CPU ' <<<"$stats")" 'stats count'
    grep -Eq '^CPU +[0-9]+\.[0-9]%$' <<<"$stats"
    grep -Eq '^CPU0 +[0-9]+\.[0-9]%$' <<<"$stats"
    local bytes='[0-9]+([.][0-9])? ([KMGTPE]i)?B'
    grep -Eq "^Memory +$bytes / $bytes$" <<<"$stats"
    grep -Eq "^eth0: +RX $bytes/s \($bytes\) +TX $bytes/s \($bytes\)$" <<<"$stats"
    if grep -q '^dummy0:' <<<"$stats"; then fail 'stats included dummy0'; fi
    grep -Eq "^/ +$bytes / $bytes \([0-9]+%\)$" <<<"$stats"
    grep -Eq "^/storage +$bytes / $bytes \([0-9]+%\)$" <<<"$stats"
    if [[ $(uname -s) == Darwin ]]; then
        stats=$(HOME="$scratch/home" script -q /dev/null "$bin" stats "$vm" --count 2 </dev/null)
    else
        stats=$(HOME="$scratch/home" script -qc "$(printf '%q ' "$bin" stats "$vm" --count 2)" /dev/null </dev/null)
    fi
    assert_eq 2 "$(grep -Fc $'\e[H\e[J'"$name_line" <<<"$stats")" 'stats redraws in a terminal'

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

    step 'Execute commands with separate streams and optional TTY'
    actual=$(printf 'stdin\n' | omvm exec "$vm" -- cat)
    assert_eq '' "$actual" 'exec defaults to EOF on stdin'
    status=0
    # shellcheck disable=SC2016 # The guest expands its positional arguments.
    actual=$(printf 'stdin\n' | omvm exec "$vm" -i -- sh -c \
        'test ! -t 0 && test ! -t 1 || exit 1; cat; printf "<%s>\n" "$@"; echo stderr >&2; exit 37' \
        _ "${args[@]}" 2>"$scratch/exec-stderr") || status=$?
    assert_eq "$(printf 'stdin\n'; printf '<%s>\n' "${args[@]}")" "$actual" 'exec stdin and argv'
    assert_eq stderr "$(cat "$scratch/exec-stderr")" 'exec stderr'
    assert_eq 37 "$status" 'exec exit status'
    omvm exec "$vm" -t -- sh -c 'test -t 0 && test -t 1' </dev/null 2>"$scratch/exec-stderr"
    assert_eq '' "$(cat "$scratch/exec-stderr")" 'exec TTY stderr'
    if printf 'stdin\n' | omvm exec "$vm" -it -- cat 2>/dev/null; then
        fail 'exec -it accepted stdin that is not a terminal'
    fi

    step 'Keep other SSH connections working while one proxy is stopped'
    guest -- yes >/dev/null &
    local writer=$! proxy
    sleep 1
    # The proxy is a child of the ssh that the background guest runs.
    proxy=$(pgrep -f -P "$writer,$(pgrep -d, -P "$writer")" "__proxy .* $vm\$")
    kill -STOP "$proxy"
    sleep 2
    status=0
    guest -- true || status=$?
    # SIGKILL also ends a stopped process.
    kill -KILL "$proxy"
    wait "$writer" || true
    assert_eq 0 "$status" 'SSH while another proxy is stopped'

    step 'Forward an SSH agent'
    guest -- sh -ec 'test ! -e /etc/ssh/ssh_host_ed25519_key && test ! -e /home/ubuntu/.ssh/authorized_keys'
    assert_eq "$(ssh-add -L)" "$(guest -- ssh-add -L)" 'forwarded agent key'
    assert_eq "$(ssh-add -L)" "$(guest -- env SSH_AUTH_SOCK=/run/ssh-agent.sock ssh-add -L)" 'fixed agent socket'
    # shellcheck disable=SC2016 # The guest expands the variable.
    assert_eq /run/ssh-agent.sock "$(printf '%s\n' 'echo "$SSH_AUTH_SOCK"' | omvm ssh "$vm")" 'agent socket in sessions'
    assert_eq C.UTF-8 "$(guest -- printenv LANG)" 'UTF-8 locale in sessions'
    ssh-add -L | guest -- sh -ec 'cat > /tmp/e2e-key.pub; ssh-add -T /tmp/e2e-key.pub'
    if guest -- ssh-add -D 2>/dev/null; then fail 'the guest removed keys from the host agent'; fi

    step 'Keep the host key and the fixed agent socket after a reboot from ProxyCommand without session forwarding'
    omvm stop "$vm"
    if omvm stats "$vm" 2>/dev/null; then fail 'stats accepted a stopped VM'; fi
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

    step 'Copy with an scp without -X'
    mkdir "$scratch/old-scp-bin"
    cat >"$scratch/old-scp-bin/scp" <<SCP
#!/bin/sh
case " \$* " in "  " | *' -X '*) echo 'usage: scp [-S program] source ... target' >&2; exit 1 ;; esac
exec $(command -v scp) "\$@"
SCP
    chmod +x "$scratch/old-scp-bin/scp"
    echo old >"$scratch/old-scp"
    PATH="$scratch/old-scp-bin:$PATH" omvm cp "$scratch/old-scp" "$vm:/home/ubuntu/old-scp"
    assert_eq old "$(guest -- cat /home/ubuntu/old-scp)" 'copy with an older scp'

    step 'Print the SSH URL'
    assert_eq "ssh://$vm.omvm" "$(omvm url "$vm")" 'SSH URL'
}
