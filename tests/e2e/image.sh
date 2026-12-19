# shellcheck shell=bash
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
    assert_eq '1/3' "$(listed_disks "$copy")" 'image VM disk sizes'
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
    assert_eq '1/2' "$(listed_disks "$copy")" 'shrunk image VM disk sizes'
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
    assert_eq '1/2' "$(listed_disks "$copy")" 'default image disk sizes'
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
