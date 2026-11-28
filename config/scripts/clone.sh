# Usage: omvm run NAME clone REPO [DIR]; REPO may be org/repo on GitHub.
if ! command -v git >/dev/null; then
    sudo apt-get update
    sudo apt-get install -y --no-install-recommends git ca-certificates
fi
repo=${1:?usage: omvm run NAME clone REPO [DIR]}
case $repo in
    *:* | /* | .*) ;;
    *) repo=git@github.com:$repo.git ;;
esac
if [ -n "${2:-}" ]; then
    git clone -- "$repo" "$2"
else
    # Keep relative repository paths valid after changing directories.
    case $repo in
        .*) repo=$PWD/$repo ;;
    esac
    mkdir -p "$HOME/apps"
    # shellcheck disable=SC2164 # omvm run sets -e.
    cd "$HOME/apps"
    git clone -- "$repo"
fi
