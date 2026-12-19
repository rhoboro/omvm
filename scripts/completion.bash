_omvm_complete() {
    local candidates candidate
    COMPREPLY=()
    candidates=$(command omvm __complete "${COMP_WORDS[@]:1:COMP_CWORD-1}")
    if [[ -z $candidates ]]; then
        compopt -o default
        return
    fi
    while IFS= read -r candidate; do
        if [[ $candidate == "$2"* ]]; then
            COMPREPLY+=("$candidate")
        fi
    done <<<"$candidates"
}
complete -F _omvm_complete omvm
