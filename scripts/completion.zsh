_omvm_complete() {
    local candidates
    candidates=$(command omvm __complete "${(@)words[2,CURRENT-1]}")
    if [[ -n $candidates ]]; then
        compadd -- "${(@f)candidates}"
    else
        _files
    fi
}
compdef _omvm_complete omvm
