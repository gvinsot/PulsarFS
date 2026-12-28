#!/bin/sh
# Usage from the repository root: sh scripts/smoke.sh [path-to-pulsarfs]
set -eu

if [ "$#" -gt 1 ]; then
    echo "Usage: sh scripts/smoke.sh [path-to-pulsarfs]" >&2
    exit 2
fi
if [ "$#" -eq 0 ]; then
    cargo build --locked
    set -- "${CARGO_TARGET_DIR:-target}/debug/pulsarfs"
fi
bin=$1
lab=$(mktemp -d)
primary=
replica=

cleanup() {
    for pid in "$primary" "$replica"; do
        if [ -n "$pid" ]; then
            kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
    done
    rm -rf -- "$lab"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

wait_for_socket() {
    attempts=0
    until [ -S "$1" ]; do
        if ! kill -0 "$2" 2>/dev/null || [ "$attempts" -ge 200 ]; then
            echo "Service failed to start at $1" >&2
            exit 1
        fi
        attempts=$((attempts + 1))
        sleep 0.05
    done
}

api="$lab/a/api.sock"
peer="$lab/b/replica.sock"
"$bin" replica "$lab/b" smoke &
replica=$!
wait_for_socket "$peer" "$replica"
"$bin" primary "$lab/a" smoke "$peer" &
primary=$!
wait_for_socket "$api" "$primary"

"$bin" create "$api" /note
"$bin" write "$api" /note 0 Hello
"$bin" sync "$api"
actual=$("$bin" cat "$api" /note)
if [ "$actual" != Hello ]; then
    echo "Unexpected read from /note: $actual" >&2
    exit 1
fi
echo "PulsarFS smoke test passed"
