# shellcheck shell=bash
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

group_network() {
    local n1=${lan_vms[0]} n2=${lan_vms[1]} n3=${lan_vms[2]} n4=${lan_vms[3]} ssh_port mtu old old_b new status=0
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
    omvm create "$n2" --no-image "${small_vm[@]}" --network lan-a --no-nat
    omvm create "$n3" --no-image "${small_vm[@]}" --network lan-a
    assert_eq '' "$(on "$n2" -- ip -4 route show default)" 'no default route on private network without NAT'
    assert_eq lan-a,lan-b "$(listed_networks "$n1")" 'NETWORKS column'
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

    step 'Drop ARP packets that claim the address of another VM'
    local ip1 ip3 lan_mac
    ip1=$(lan_ip lan-a "$n1")
    ip3=$(lan_ip lan-a "$n3")
    lan_reach "$n3" "$n1.omvm" "$n1"
    # shellcheck disable=SC2016 # For awk.
    lan_mac=$(on "$n3" -- ip neigh show "$ip1" | awk '{ print $5 }')
    # Linux ignores a new MAC address within a second of the last one.
    sleep 2
    # shellcheck disable=SC2016 # The guest expands its positional arguments.
    on "$n2" -- sudo sh -c 'ip addr add "$0/32" dev eth0 && ip neigh flush dev eth0 &&
        echo x | socat -u - "UDP4-SENDTO:$1:7002,bind=$0"; sleep 1; ip addr del "$0/32" dev eth0' "$ip1" "$ip3"
    assert_eq "$lan_mac" "$(on "$n3" -- ip neigh show "$ip1" | awk '{ print $5 }')" "MAC address of $n1 in $n3"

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
    assert_eq lan-a "$(listed_networks "$n3")" "networks of $n3 after a failed update"
    on "$n4" -- sudo mv /usr/bin/flock /usr/bin/flock.off
    expect_error "not updated in: $n4 " update "$n3" --network lan-a --network lan-b
    local joined
    joined=$(lan_ip lan-b "$n3")
    [[ -n $joined ]] || fail 'update did not save the new membership'
    assert_eq '' "$(lan_names "$n4" "$joined")" "missing names of $n3 in $n4"
    on "$n4" -- sudo mv /usr/bin/flock.off /usr/bin/flock
    omvm update "$n3" --network lan-a --network lan-b | grep -F 'networks lan-a,lan-b'
    assert_eq stopped "$(listed_state "$n3")" "$n3 after update"
    assert_eq "$n3.lan-a.omvm" "$(lan_names "$n1" "$(lan_ip lan-a "$n3")")" "ambiguous names of $n3 in $n1"
    assert_eq "$n3.lan-b.omvm" "$(lan_names "$n1" "$(lan_ip lan-b "$n3")")" "second names of $n3 in $n1"
    assert_eq "$n3.lan-b.omvm $n3.omvm" "$(lan_names "$n4" "$(lan_ip lan-b "$n3")")" "names of $n3 in $n4"

    step 'Retry removing old names from a network the VM has already left'
    on "$n4" -- sudo mv /usr/bin/flock /usr/bin/flock.off
    expect_error "not updated in: $n4 " update "$n3" --network lan-a
    assert_eq '' "$(lan_ip lan-b "$n3")" "saved removal of $n3 from lan-b"
    assert_eq "$n3.lan-b.omvm $n3.omvm" "$(lan_names "$n4" "$joined")" "stale names of $n3 in $n4"
    omvm network create unrelated >/dev/null
    omvm network delete unrelated
    on "$n4" -- sudo mv /usr/bin/flock.off /usr/bin/flock
    omvm update "$n3" --network lan-a
    assert_eq '' "$(lan_names "$n4" "$joined")" "names of $n3 after retrying its removal"
    omvm update "$n3" --network lan-a --network lan-b
    omvm start "$n3"
    assert_eq "$n4.lan-b.omvm $n4.omvm" "$(lan_names "$n3" "$(lan_ip lan-b "$n4")")" "names of $n4 in $n3 after start"
    lan_serve "$n3"
    lan_reach "$n4" "$n3.omvm" "$n3"
    lan_reach "$n1" "$n3.lan-b.omvm" "$n3"

    step 'Follow restarts and survive a killed worker'
    on "$n1" -- sudo touch -t 200001010000 /etc/hosts
    local hosts_mtime hosts_generation
    hosts_mtime=$(on "$n1" -- stat -c %Y /etc/hosts)
    hosts_generation=$(<"$OMVM_HOME/$n1/hosts-generation")
    omvm stop "$n1"
    omvm network create unrelated >/dev/null
    omvm network delete unrelated
    omvm start "$n1"
    assert_eq "$hosts_mtime" "$(on "$n1" -- stat -c %Y /etc/hosts)" 'unchanged hosts file after restart'
    assert_eq 'keep.example' "$(lan_names "$n1" 10.9.9.9)" 'unmanaged line after restart'
    [[ $(<"$OMVM_HOME/$n1/hosts-generation") -gt $hosts_generation ]] || fail 'restart did not record the new hosts generation'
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
    old_b=$(lan_ip lan-b "$n3")
    omvm stop "$n3"
    omvm update "$n3" --no-network >/dev/null 2>"$scratch/lan-update" || status=$?
    [[ $status != 0 ]] || fail 'update succeeded without updating a guest'
    grep -q "not updated in: $n2 " "$scratch/lan-update" || fail "update did not name $n2: $(cat "$scratch/lan-update")"
    assert_eq '' "$(lan_names "$n1" "$old")" "names of $n3 left in $n1"
    assert_eq '' "$(lan_names "$n4" "$old_b")" "names of $n3 left in $n4 after $n2 failed"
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
    expect_error 'could not update /etc/hosts' start "$n4"
    assert_eq stopped "$(listed_state "$n4")" "$n4 after a failed start"

    step 'Delete VMs and networks'
    omvm delete "$n4" -f
    if on "$n1" -- getent hosts "$n4.omvm"; then fail "$n1 kept the names of a deleted VM"; fi
    if omvm network delete lan-b 2>/dev/null; then fail 'deleted a network with VMs'; fi
    # First the guest without sudo, which no update can reach.
    omvm delete "$n2" -f

    step 'Stop the running VMs together'
    omvm start "$n3" >/dev/null
    omvm stop --all >"$scratch/stop-all"
    for name in "$n1" "$n3"; do
        grep -qx "$name" "$scratch/stop-all" || fail "stop --all did not name $name"
        assert_eq stopped "$(listed_state "$name")" "$name after stop --all"
    done
    if [[ -d $OMVM_HOME/$vm ]]; then omvm start "$vm"; fi

    step 'Save no VM when its network is full'
    omvm network create lan-c --subnet 192.168.78.0/30 >/dev/null
    omvm update "$n1" --network lan-a --network lan-b --network lan-c >/dev/null
    omvm update "$n3" --network lan-a --network lan-c >/dev/null
    expect_error 'network lan-c has no free address' create "$n4" --no-image "${small_vm[@]}" --network lan-c
    [[ ! -e $OMVM_HOME/$n4 ]] || fail 'create saved a VM off its network'

    step 'Save nothing when update joins a full network'
    omvm create "$n4" --no-image "${small_vm[@]}" >/dev/null
    omvm stop "$n4"
    local settings
    settings=$(cat "$OMVM_HOME/$n4/config")
    expect_error 'network lan-c has no free address' update "$n4" --network lan-c -p 7100:80
    assert_eq "$settings" "$(cat "$OMVM_HOME/$n4/config")" 'settings after a failed update'
    for name in "$n1" "$n3" "$n4"; do omvm delete "$name" -f; done
    for net in lan-a lan-b lan-c; do omvm network delete "$net"; done
    assert_eq NAME$'\t'SUBNET "$(omvm network list)" 'networks after delete'
}
