#!/bin/sh
# Privileged part of docker-local.sh --connect. Keep the driver and its
# supervisor under the same account so a failed attachment stops the driver.
set -eu
bin=$1
api=$2
mount=$3
plugin=$4
shift 4

mkdir -p "$mount"
"$bin" docker "$api" "$mount" "$plugin" --attach "$@" &
driver=$!
stop_driver() {
    kill "$driver" 2>/dev/null || true
    wait "$driver" 2>/dev/null || true
}
trap stop_driver EXIT
trap 'exit 1' HUP INT TERM

attempts=0
until [ -S "$plugin" ]; do
    if ! kill -0 "$driver" 2>/dev/null || [ "$attempts" -ge 300 ]; then
        echo "PulsarFS driver did not start" >&2
        exit 1
    fi
    attempts=$((attempts + 1))
    sleep 0.1
done

# Only announce success once Docker has accepted the whole selection.
for binding do
    docker volume create --driver pulsarfs "${binding%=*}" >/dev/null
done
for binding do
    echo "PulsarFS ready: ${binding%=*}"
done
wait "$driver"
