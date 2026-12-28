#!/bin/sh
# Run a fixed pair and the Docker driver in the foreground on a test host.
# See docs/docker-local.md. Only the driver and host checks need sudo.
set -eu

fail() {
    echo "docker-local: $*" >&2
    exit 1
}

sudo test -c /dev/fuse || fail "FUSE is required (/dev/fuse)"
info=$(sudo docker info --format '{{.OSType}} {{.SecurityOptions}}')
case "$info" in
    *rootless*|*userns*) fail "Use rootful Docker without user namespace remapping" ;;
    linux*) ;;
    *) fail "Use a local Linux Docker Engine" ;;
esac
sudo test ! -e /run/docker/plugins/pulsarfs.sock ||
    fail "A PulsarFS driver socket already exists on this host"

cargo build --locked --release
bin=${CARGO_TARGET_DIR:-target}/release/pulsarfs
mount=/srv/pulsarfs-local
sudo mkdir -p /run/docker/plugins "$mount"

umask 077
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
