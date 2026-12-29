# Docker Engine from Docker's apt repository, as in its Ubuntu installation guide.
sudo apt-get update
sudo apt-get install -y --no-install-recommends ca-certificates curl
sudo install -m 0755 -d /etc/apt/keyrings
sudo curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc
sudo chmod a+r /etc/apt/keyrings/docker.asc
# shellcheck disable=SC1091 # Provided by the guest.
sudo tee /etc/apt/sources.list.d/docker.sources >/dev/null <<EOF
Types: deb
URIs: https://download.docker.com/linux/ubuntu
Suites: $(. /etc/os-release && echo "${UBUNTU_CODENAME:-$VERSION_CODENAME}")
Components: stable
Architectures: $(dpkg --print-architecture)
Signed-By: /etc/apt/keyrings/docker.asc
EOF
sudo apt-get update
# libkrunfw supports nftables instead of legacy iptables.
sudo apt-get install -y docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin nftables
# Docker's post-installation step: use Docker without sudo from the next login.
sudo usermod -aG docker "$USER"

# There is no systemd: omvm-init runs these hooks at start and stop.
sudo mkdir -p /etc/omvm/start.d /etc/omvm/stop.d
sudo tee /etc/omvm/start.d/docker >/dev/null <<'HOOK'
#!/bin/sh
set -eu
pidof dockerd >/dev/null && exit 0
mountpoint -q /storage || { echo '/storage not mounted' >&2; exit 1; }
mkdir -p /storage/docker /storage/containerd /var/lib/docker /var/lib/containerd
mountpoint -q /var/lib/docker || mount --bind /storage/docker /var/lib/docker
mountpoint -q /var/lib/containerd || mount --bind /storage/containerd /var/lib/containerd

echo 1 > /proc/sys/net/ipv4/ip_forward
# While stopping, dockerd checks on a containerd it started only once a second.
setsid containerd </dev/null >/tmp/containerd.log 2>&1 &
setsid flock -o /run/dockerd.lock dockerd --containerd=/run/containerd/containerd.sock \
    --firewall-backend=nftables </dev/null >/tmp/dockerd.log 2>&1 &
HOOK
sudo tee /etc/omvm/stop.d/docker >/dev/null <<'HOOK'
#!/bin/sh
# dockerd stops its containers on TERM; wait so they shut down cleanly.
pids=$(pidof dockerd) || exit 0
# shellcheck disable=SC2086 # One argument per PID.
kill -TERM $pids
if flock -w 12 /run/dockerd.lock true; then
    # A dockerd that an older start hook started holds no lock.
    for _ in $(seq 1 240); do
        pidof dockerd >/dev/null || exit 0
        sleep 0.05
    done
fi
echo 'dockerd did not stop within 12s' >&2
exit 1
HOOK
sudo chmod +x /etc/omvm/start.d/docker /etc/omvm/stop.d/docker
sudo /etc/omvm/start.d/docker

# Report a daemon that fails to come up right after installation. This session
# predates the docker group membership, hence sudo.
for _ in $(seq 1 45); do
    sudo docker info >/dev/null 2>&1 && exit 0
    pidof dockerd >/dev/null || break
    sleep 1
done
cat /tmp/containerd.log /tmp/dockerd.log >&2
exit 1
