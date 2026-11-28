sudo apt-get update
sudo apt-get install -y --no-install-recommends ca-certificates curl git

# GitHub's published host key, not an unauthenticated ssh-keyscan at boot.
install -d -m 0700 ~/.ssh
echo 'github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl' >> ~/.ssh/known_hosts
# git config --global user.name 'Your Name'
# git config --global user.email you@example.com
