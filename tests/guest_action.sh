#!/bin/sh
set -eu
client=$(dirname "$0")/../guest/omvm-action
mock=$(mktemp -d)
trap 'rm -rf "$mock"' EXIT
# Runs the client through the command in the arguments, if any.
run() {
    # shellcheck disable=SC2016 # Expanded by the inner shell.
    PATH="$mock:$PATH" STAGE=/run/omvm ACTION_PORT=1 REQUEST_VERSION=test OMVM_ACTION_IO='' \
        "$@" sh -c 'export ACTION_CLIENT_PID=$$; exec sh "$1" id' _ "$client"
}

cat >"$mock/socat" <<'MOCK'
#!/bin/sh
case $OMVM_ACTION_IO in
    send) cp "$OMVM_ACTION_MESSAGE" "${0%/*}/message" ;;
    status) kill -INT "$ACTION_CLIENT_PID" && echo 37 ;;
    cancel) touch "${0%/*}/cancelled" ;;
esac
MOCK
chmod +x "$mock/socat"

status=0
run </dev/null || status=$?
if [ "$status" -ne 37 ] || [ -e "$mock/cancelled" ]; then
    printf 'Expected exit 37 and no cancel during status retrieval; got exit %s\n' "$status" >&2
    exit 1
fi

printf 'some input' | run || :
if [ "$(tail -c 13 "$mock/message" | tr '\0' '|')" != '10|some input' ]; then
    echo 'Expected the request to end with the length of stdin and stdin' >&2
    exit 1
fi

# Interrupted, as by Ctrl-C, while it waits for the rest of stdin.
status=0
{ printf 'secret %s' "$$"; sleep 1; } | run timeout -s INT 0.5 || status=$?
if [ "$status" -ne 124 ]; then
    printf 'Expected the client to wait for stdin until the timeout; got exit %s\n' "$status" >&2
    exit 1
fi
if grep -ls "^secret $$\$" /tmp/.omvm-action-*-in; then
    echo 'Expected no input file after an interruption' >&2
    exit 1
fi
