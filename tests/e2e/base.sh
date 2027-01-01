# shellcheck shell=bash
group_base() {
    local base_img=$OMVM_HOME/.base/base.img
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
    if [[ -n ${OMVM_E2E_SAVE_BASE:-} ]]; then clone_dir "$OMVM_HOME/.base" "$OMVM_E2E_SAVE_BASE"; fi
}
