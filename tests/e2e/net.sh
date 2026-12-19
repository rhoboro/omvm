# shellcheck shell=bash
nat_child() {
    ps -A -o pid= -o ppid= -o args= |
        awk -v parent="$1" '$2 == parent && !found {
            for (i = 3; i <= NF; i++) if ($i == "__nat") { print $1; found = 1; break }
        }'
}

# The record is outside the guest's overlay, in the boot mount namespace.
# Removing it reproduces a VM that an older omvm ran last.
forget_resolv_record() { guest -- sudo rm /proc/1/root/run/omvm/disk/resolv.conf; }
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
    guest -- env RES_OPTIONS=use-vc timeout 10 getent ahostsv4 archive.ubuntu.com
    if guest -- socat -T2 /dev/null TCP4:192.168.240.2:80,connect-timeout=1; then
        fail 'NAT gateway unexpectedly exposes a control API'
    fi
    step "Resolve a name from the host's /etc/hosts"
    local guest_hosts hosts_address='' hosts_name=''
    guest_hosts=$(guest -- cat /etc/hosts)
    read -r hosts_address hosts_name <<EOF || true
$(awk '$1 ~ /^[0-9]+(\.[0-9]+){3}$/ { for (i = 2; i <= NF && $i !~ /^#/; i++) print $1, $i }' /etc/hosts |
    while read -r address name; do
        printf '%s\n' "$guest_hosts" | grep -Fqw -- "$name" || { echo "$address $name"; break; }
    done)
EOF
    if [ -n "$hosts_name" ]; then
        guest -- timeout 10 getent ahostsv4 "$hosts_name" | grep -F "$hosts_address"
        guest -- env RES_OPTIONS=use-vc timeout 10 getent ahostsv4 "$hosts_name" | grep -F "$hosts_address"
    fi
    step 'Exchange TCP and UDP payloads through NAT to a host LAN address'
    local fixture_file attempt nat_host nat_port nat_loop_port nat_closed_port icmp
    fixture_file=$scratch/nat-fixture
    python3 - "$fixture_file" >"$scratch/nat-fixture.log" 2>&1 <<'PY' &
import select
import socket
import sys
import time

route = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
route.connect(("192.0.2.1", 9))
host = route.getsockname()[0]
route.close()
tcp = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
tcp.bind((host, 0))
port = tcp.getsockname()[1]
loopback = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
loopback.bind(("127.0.0.1", 0))
loopback_port = loopback.getsockname()[1]
loopback.listen(1)
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
udp.bind((host, port))
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as closed:
    closed.bind((host, 0))
    closed_port = closed.getsockname()[1]
tcp.listen(1)
with open(sys.argv[1], "w") as ready:
    ready.write(f"{host} {port} {loopback_port} {closed_port}\n")
    ready.flush()
done = set()
deadline = time.monotonic() + 25
while len(done) < 2 and time.monotonic() < deadline:
    readable, _, _ = select.select([tcp, udp], [], [], 1)
    for listener in readable:
        if listener is tcp:
            conn, _ = tcp.accept()
            with conn:
                conn.settimeout(5)
                data = conn.recv(1024)
                conn.sendall(b"tcp:" + data)
            done.add("tcp")
        else:
            data, peer = udp.recvfrom(1024)
            udp.sendto(b"udp:" + data, peer)
            done.add("udp")
tcp.close()
udp.close()
loopback.close()
if len(done) != 2:
    raise SystemExit(f"fixture timed out waiting for protocols: {done}")
PY
    nat_fixture_pid=$!
    for attempt in {1..50}; do
        [[ -s $fixture_file ]] && break
        kill -0 "$nat_fixture_pid" 2>/dev/null || {
            cat "$scratch/nat-fixture.log" >&2
            fail 'outbound NAT fixture exited before ready'
        }
        sleep 0.1
    done
    [[ -s $fixture_file ]] || fail 'outbound NAT fixture did not become ready'
    read -r nat_host nat_port nat_loop_port nat_closed_port <"$fixture_file"
    if guest -- socat -T2 /dev/null "TCP4:192.168.240.2:$nat_loop_port,connect-timeout=1"; then
        fail 'guest reached a host service bound only to 127.0.0.1'
    fi
    # shellcheck disable=SC2016 # The guest expands the fixture address and port.
    assert_eq 'tcp:outbound' "$(guest -- sh -c \
        'printf outbound | timeout 5 socat -T3 - "TCP4:$1:$2"' _ "$nat_host" "$nat_port")" 'outbound TCP payload'
    # Don't send an empty datagram on EOF after the one-shot server has closed.
    # shellcheck disable=SC2016 # The guest expands the fixture address and port.
    assert_eq 'udp:outbound' "$(guest -- sh -c \
        'printf outbound | timeout 5 socat -T3 - "UDP4:$1:$2,shut-none"' _ "$nat_host" "$nat_port")" 'outbound UDP payload'
    step 'Report ICMP errors to the guest'
    # Unprivileged macOS sockets cannot read the ICMP errors that the host receives.
    if [[ $(uname -s) == Linux ]]; then
        # shellcheck disable=SC2016 # The guest expands the fixture address and port.
        icmp=$(guest -- sh -c 'printf x | timeout 5 socat -T3 - "UDP4:$1:$2"' _ "$nat_host" "$nat_closed_port" 2>&1 || true)
        [[ $icmp == *'Connection refused'* ]] || fail "host port unreachable did not reach the guest: $icmp"
    fi
    icmp=$(guest -- socat -T3 /dev/null TCP4:192.0.2.1:9,ip-ttl=1,connect-timeout=3 2>&1 || true)
    [[ $icmp == *'No route to host'* ]] || fail "expired TTL did not reach the guest: $icmp"
    wait "$nat_fixture_pid" || { cat "$scratch/nat-fixture.log" >&2; fail 'outbound NAT fixture failed'; }
    unset nat_fixture_pid
    serve_http
    assert_eq 'project persisted' "$(get_http "$http_port")" 'forwarded HTTP with custom subnet'
    omvm stop "$vm"
    omvm start "$vm"
    guest -- ip -4 addr show dev eth0 | grep -F 'inet 10.0.2.15/24 '

    step 'Stop the NAT child and release its forwarded port after a killed worker'
    local worker nat attempt
    worker=$(head -1 "$OMVM_HOME/$vm/lease")
    nat=$(nat_child "$worker")
    [[ -n $nat ]] || fail 'NAT child is missing'
    kill -KILL "$worker"
    for attempt in {1..100}; do
        [[ $(listed_state "$vm") == stopped ]] && break
        [[ $attempt != 100 ]] || fail 'worker did not release its lease after SIGKILL'
        sleep 0.05
    done
    omvm start "$vm" || { tail -30 "$OMVM_HOME/$vm/console.log"; fail 'restart after SIGKILL'; }
    for attempt in {1..100}; do
        [[ $(ps -o stat= -p "$nat") =~ ^[[:space:]]*[^Z[:space:]] ]] || break
        [[ $attempt != 100 ]] || fail 'NAT child outlived the worker'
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

    step 'Disable NAT without losing SSH or temporary forwarding'
    if omvm create "$copy" --no-nat -p "$http_port:8080" "${small_vm[@]}" 2>"$scratch/nat-error"; then
        fail 'create accepted a port mapping with NAT off'
    fi
    grep -F 'port mappings require NAT' "$scratch/nat-error"
    [[ ! -e $OMVM_HOME/$copy ]] || fail 'invalid create saved a VM'
    assert_eq 'nameserver 10.0.2.2' "$(guest -- sudo cat /proc/1/root/run/omvm/disk/resolv.conf)" 'record of resolv.conf'
    forget_resolv_record
    omvm stop "$vm"
    if omvm update "$vm" --no-nat 2>"$scratch/nat-error"; then
        fail 'update accepted a port mapping with NAT off'
    fi
    grep -F 'port mappings require NAT' "$scratch/nat-error"
    omvm update "$vm" --no-nat --remove-port "$http_port"
    # Exercise the pruned boot root even when reusing an older base.
    rm -f "$OMVM_HOME/$vm/root/"{bin,sbin,usr/bin,usr/sbin}/rm
    omvm start "$vm"
    # Kernels can expose software devices (e.g. dummy0) even without virtio-net.
    # shellcheck disable=SC2016 # The guest expands the loop variable.
    guest -- sh -ec 'for iface in /sys/class/net/*; do test ! -e "$iface/device"; done'
    assert_eq '' "$(guest -- ip -4 route show default)" 'no default route with NAT off'
    guest -- test ! -e /etc/resolv.conf
    if [[ -n $(nat_child "$(head -1 "$OMVM_HOME/$vm/lease")") ]]; then
        fail 'NAT child is running with NAT off'
    fi
    if guest -- socat -T3 /dev/null TCP4:10.0.2.2:80,connect-timeout=3; then
        fail 'NAT gateway is reachable with NAT off'
    fi
    assert_eq 'project persisted' "$(guest -- cat persist)" 'SSH with NAT off'
    assert_eq off "$(omvm list | awk -F '\t' -v vm="$vm" '$1 == vm { print $(NF - 1) }')" 'NAT column'
    # shellcheck disable=SC2016 # The guest expands its positional argument.
    guest -- sh -c '
        nohup socat "TCP4-LISTEN:$1,bind=127.0.0.1,reuseaddr,fork" \
            EXEC:/usr/local/bin/omvm-e2e-http </dev/null >/tmp/omvm-e2e-callback.log 2>&1 &
    ' _ "$http_port"
    HOME="$scratch/home" "$bin" forward "$vm" "$http_port" &
    forward_pid=$!
    assert_eq 'project persisted' "$(get_http "$http_port")" 'SSH forwarding with NAT off'
    kill "$forward_pid"
    wait "$forward_pid" || true
    unset forward_pid

    step 'Keep NAT disabled in rescue mode'
    omvm stop "$vm"
    omvm start "$vm" --rescue
    on "$vm" -- test -f /rescue/home/ubuntu/app/persist
    assert_eq '' "$(on "$vm" -- ip -4 route show default)" 'no default route in rescue mode with NAT off'

    step 'Keep a resolv.conf that omvm did not write'
    omvm stop "$vm"
    # Without NAT, an invalid OMVM_NAT_SUBNET does not matter.
    OMVM_NAT_SUBNET=invalid omvm start "$vm"
    guest -- sudo sh -ec 'echo "nameserver 10.0.2.2" >/etc/resolv.user; ln -s resolv.user /etc/resolv.conf'
    omvm stop "$vm"
    omvm start "$vm"
    guest -- test -L /etc/resolv.conf
    guest -- sudo sh -ec 'rm /etc/resolv.conf /etc/resolv.user; echo "nameserver 192.168.50.53" >/etc/resolv.conf'
    forget_resolv_record
    omvm stop "$vm"
    omvm start "$vm"
    assert_eq 'nameserver 192.168.50.53' "$(guest -- cat /etc/resolv.conf)" "user's resolv.conf after an upgrade"
    guest -- sudo rm /etc/resolv.conf

    step 'Keep unrecognized custom DNS from a VM without an ownership record'
    omvm stop "$vm"
    omvm update "$vm" --nat
    OMVM_NAT_SUBNET=192.168.240.0/24 omvm start "$vm"
    guest -- grep -Fx 'nameserver 192.168.240.2' /etc/resolv.conf
    forget_resolv_record
    omvm stop "$vm"
    omvm update "$vm" --no-nat
    omvm start "$vm"
    assert_eq 'nameserver 192.168.240.2' "$(guest -- cat /etc/resolv.conf)" 'unrecognized custom DNS'
    assert_eq '' "$(guest -- sudo cat /proc/1/root/run/omvm/disk/resolv.conf)" 'custom DNS is not owned by omvm'
    omvm stop "$vm"
    OMVM_NAT_SUBNET=192.168.240.0/24 omvm start "$vm"
    assert_eq 'nameserver 192.168.240.2' "$(guest -- cat /etc/resolv.conf)" 'custom DNS on a later boot with the original subnet'
    guest -- sudo rm /etc/resolv.conf

    step 'Re-enable NAT and its port mapping'
    omvm stop "$vm"
    omvm update "$vm" --nat -p "$http_port:8080"
    omvm start "$vm"
    guest -- grep -Fx 'nameserver 10.0.2.2' /etc/resolv.conf
    serve_http
    assert_eq 'project persisted' "$(get_http "$http_port")" 'forwarding after restoring NAT'

    step 'Write DNS through an absolute link in /etc/resolv.conf'
    guest -- sudo ln -sf /etc/resolv.user /etc/resolv.conf
    omvm stop "$vm"
    omvm start "$vm"
    guest -- test -L /etc/resolv.conf
    assert_eq 'nameserver 10.0.2.2' "$(guest -- cat /etc/resolv.user)" 'DNS behind an absolute link'
    guest -- sudo rm /etc/resolv.conf /etc/resolv.user
}
