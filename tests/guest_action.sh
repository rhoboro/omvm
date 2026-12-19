#!/bin/sh
set -eu
client=$(dirname "$0")/../guest/omvm-action
mock=$(mktemp -d)
trap 'rm -rf "$mock"' EXIT

cat >"$mock/socat" <<'MOCK'
#!/bin/sh
case $OMVM_ACTION_IO in
    send) exit 0 ;;
    status) kill -INT "$ACTION_CLIENT_PID" && echo 37 ;;
    cancel) touch "${0%/*}/cancelled" ;;
esac
MOCK
chmod +x "$mock/socat"

status=0
PATH="$mock:$PATH" STAGE=/run/omvm ACTION_PORT=1 REQUEST_VERSION=test OMVM_ACTION_IO='' \
    sh -c 'export ACTION_CLIENT_PID=$$; exec sh "$1" id' _ "$client" </dev/null || status=$?
if [ "$status" -ne 37 ] || [ -e "$mock/cancelled" ]; then
    printf 'Expected exit 37 and no cancel during status retrieval; got exit %s\n' "$status" >&2
    exit 1
fi
