#!/bin/sh
# Serve, inspect, configure or attach Docker volumes. See docs/docker-local.md.
set -eu

fail() {
    echo "docker-local: $*" >&2
    exit 1
}

usage() {
    fail "Usage: sh scripts/docker-local.sh [--list [--json] [USER@HOST] | --limit NAME=INO SIZE INODES [USER@HOST] | --access NAME=INO UID:GID MODE [USER@HOST] | --connect USER@HOST NAME[=INO] ...]"
}

check_volume() {
    case "${1%%=*}" in
        ''|[!a-zA-Z0-9]*|*[!a-zA-Z0-9_.-]*) fail "Invalid Docker volume name" ;;
    esac
    case "$1" in
        *=|*=*[!0-9]*) fail "Expected a numeric volume inode" ;;
    esac
}

action=serve
host=
format=
if [ "$#" -ne 0 ]; then
    option=$1
    shift
    case "$option" in
        --list)
            action=list
            if [ "${1-}" = --json ]; then
                format=--json
                shift
            fi
            [ "$#" -le 1 ] || usage
            ;;
        --limit|--access)
            action=${option#--}
            [ "$#" -eq 3 ] || [ "$#" -eq 4 ] || usage
            case "$1" in *=*) check_volume "$1" ;; *) usage ;; esac
            binding=$1
            first=$2
            second=$3
            shift 3
            ;;
        --connect) [ "$#" -ge 2 ] || usage; action=connect ;;
        *) usage ;;
    esac
fi
if [ "$#" -ne 0 ]; then
    host=$1
    shift
    case "$host" in ''|-*) fail "Expected an SSH destination" ;; esac
    for volume do
        check_volume "$volume"
    done
    command -v ssh >/dev/null || fail "Install the OpenSSH client"
fi

plugin=/run/docker/plugins/pulsarfs.sock
if [ "$action" = serve ] || [ "$action" = connect ]; then
    sudo test -c /dev/fuse || fail "FUSE is required (/dev/fuse)"
    info=$(sudo docker info --format '{{.OSType}} {{.SecurityOptions}}')
    case "$info" in
        *rootless*|*userns*) fail "Use rootful Docker without user namespace remapping" ;;
        linux*) ;;
        *) fail "Use a local Linux Docker Engine" ;;
    esac
    sudo test ! -e "$plugin" ||
        fail "A PulsarFS driver socket already exists on this host"
fi

cargo build --locked --release
bin=${CARGO_TARGET_DIR:-target}/release/pulsarfs

umask 077
data=$HOME/.pulsarfs-local
api=$data/primary/api.sock
if [ -n "$host" ]; then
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
fi

if [ "$action" = list ]; then
    if [ -n "$format" ]; then set -- "$format"; fi
    "$bin" docker-volumes "$api" "$@"
    exit 0
fi

if [ "$action" = limit ] || [ "$action" = access ]; then
    "$bin" "docker-$action" "$api" "$binding" "$first" "$second"
    exit 0
fi

sudo mkdir -p /run/docker/plugins
if [ "$action" = connect ]; then
    # Verify the full selection before starting the privileged driver.
    bindings=$("$bin" docker-volumes "$api" "$@") ||
        fail "Check the selected volumes and the local launcher on $host."
    set --
    while IFS= read -r binding; do
        set -- "$@" "$binding"
    done <<EOF
$bindings
EOF
    sudo sh scripts/docker-attach.sh "$bin" "$api" /srv/pulsarfs-client "$plugin" "$@"
    exit 0
fi

mount=/srv/pulsarfs-local
sudo mkdir -p "$mount"
mkdir -p "$data"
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
