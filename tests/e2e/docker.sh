# shellcheck shell=bash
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
