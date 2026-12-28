#!/bin/sh
# Serve a local pair or connect a second Docker host. See docs/docker-local.md.
set -eu

fail() {
    echo "docker-local: $*" >&2
    exit 1
}

mount=/srv/pulsarfs-local
if [ "$#" -ne 0 ]; then
    [ "$#" -ge 3 ] && [ "$1" = --connect ] ||
        fail "Usage: sh scripts/docker-local.sh [--connect USER@HOST VOLUME ...]"
    host=$2
    shift 2
    case "$host" in ''|-*) fail "Expected an SSH destination" ;; esac
    for volume do
        case "$volume" in
            ''|[!a-zA-Z0-9]*|*[!a-zA-Z0-9_.-]*) fail "Invalid Docker volume name" ;;
        esac
    done
    command -v ssh >/dev/null || fail "Install the OpenSSH client"
    mount=/srv/pulsarfs-client
fi

plugin=/run/docker/plugins/pulsarfs.sock
sudo test -c /dev/fuse || fail "FUSE is required (/dev/fuse)"
info=$(sudo docker info --format '{{.OSType}} {{.SecurityOptions}}')
case "$info" in
    *rootless*|*userns*) fail "Use rootful Docker without user namespace remapping" ;;
    linux*) ;;
    *) fail "Use a local Linux Docker Engine" ;;
esac
sudo test ! -e "$plugin" ||
    fail "A PulsarFS driver socket already exists on this host"

cargo build --locked --release
bin=${CARGO_TARGET_DIR:-target}/release/pulsarfs
sudo mkdir -p /run/docker/plugins

umask 077
if [ "$#" -ne 0 ]; then
    # One private master per run. Discover A's home without guessing its path
    # or asking the user to authenticate twice.
    tunnel=$(mktemp -d /tmp/pulsarfs.XXXXXXXX)
    control=$tunnel/control
    api=$tunnel/api.sock
    disconnect() {
        ssh -S "$control" -O exit -- "$host" 2>/dev/null || true
        rm -f -- "$api" "$control"
        rmdir "$tunnel"
    }
    trap disconnect EXIT
    trap 'exit 1' HUP INT TERM
    remote=$(ssh -T -a -x -M -S "$control" -o ControlPersist=yes \
        -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -- "$host" \
        'printf "%s\n" "$HOME/.pulsarfs-local/primary/api.sock"')
    case "$remote" in
        *:*|*[[:cntrl:]]*) fail "Invalid remote socket path" ;;
        /*) ;;
        *) fail "Expected an absolute remote socket path" ;;
    esac
    ssh -S "$control" -O forward -L "$api:$remote" -- "$host"
    # Replace each name in the argument list with the identity seen through
    # the tunnel. Resolve them all before starting the privileged driver.
    for volume do
        ino=$("$bin" stat "$api" "/.pulsarfs-docker/$volume" ino) ||
            fail "Cannot reach volume $volume on $host. Check the name and the local launcher there."
        shift
        set -- "$@" "$volume=$ino"
    done
    sudo sh scripts/docker-attach.sh "$bin" "$api" "$mount" "$plugin" "$@"
    exit 0
fi

sudo mkdir -p "$mount"
data=$HOME/.pulsarfs-local
mkdir -p "$data"
api=$data/primary/api.sock
replica=
primary=

cleanup() {
    for pid in "$primary" "$replica"; do
        if [ -n "$pid" ]; then
            kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

"$bin" replica "$data/replica" docker-local &
replica=$!
"$bin" primary "$data/primary" docker-local "$data/replica/replica.sock" &
primary=$!

# Sockets can survive a restart. Wait for a round trip to both copies.
attempts=0
until "$bin" sync "$api" 2>/dev/null; do
    kill -0 "$primary" 2>/dev/null || fail "Primary stopped"
    kill -0 "$replica" 2>/dev/null || fail "Replica stopped"
    attempts=$((attempts + 1))
    [ "$attempts" -lt 100 ] || fail "Storage services did not synchronize"
    sleep 0.1
done
sudo "$bin" docker "$api" "$mount"
