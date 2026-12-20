#!/bin/sh
# Usage: sh tests/fuse.sh [path-to-pulsarfs]. Requires a real Linux FUSE device.
set -eu
bin=${1:-target/debug/pulsarfs}
work=$(mktemp -d)
a="$work/a"
b="$work/b"
api="$work/primary/api.sock"
pids=""

mounted() {
    awk -v dir="$1" '$2 == dir {found=1} END {exit !found}' /proc/mounts
}

cleanup() {
    for dir in "$a" "$b"; do
        if mounted "$dir"; then
            if command -v fusermount3 >/dev/null; then fusermount3 -u "$dir"; else umount "$dir"; fi
        fi
    done
    for pid in $pids; do kill "$pid" 2>/dev/null || true; done
    wait || true
    if ! mounted "$a" && ! mounted "$b"; then rm -rf "$work"; fi
}
trap cleanup EXIT
trap 'exit 1' INT TERM

wait_for() {
    n=0
    until "$@"; do
        n=$((n + 1))
        if [ "$n" -gt 200 ]; then echo "Timed out waiting for $*" >&2; exit 1; fi
        sleep 0.05
    done
}

mkdir "$a" "$b"
"$bin" replica "$work/replica" smoke &
pids="$!"
wait_for test -S "$work/replica/replica.sock"
"$bin" primary "$work/primary" smoke "$work/replica/replica.sock" &
pids="$pids $!"
wait_for test -S "$api"
for dir in "$a" "$b"; do
    "$bin" mount "$api" "$dir" &
    pids="$pids $!"
    wait_for mounted "$dir"
done

mkdir "$a/docs"
printf alpha > "$b/docs/note"
test "$(cat "$a/docs/note")" = alpha
printf beta >> "$a/docs/note"
test "$(cat "$b/docs/note")" = alphabeta
printf Z | dd of="$b/docs/note" bs=1 seek=1 conv=notrunc,fsync 2>/dev/null
test "$(cat "$a/docs/note")" = aZphabeta
truncate -s 3 "$a/docs/note"
test "$(cat "$b/docs/note")" = aZp
mv "$b/docs/note" "$b/moved"
test ! -e "$a/docs/note"
rmdir "$a/docs"
test "$(ls "$b")" = moved
exec 3< "$a/moved"
rm "$b/moved"
printf new > "$b/moved"
test "$(cat <&3)" = aZp
exec 3<&-
test "$(cat "$a/moved")" = new
if command -v flock >/dev/null && flock -n "$b/moved" true; then
    echo "Unexpected mount-local lock" >&2
    exit 1
fi
# An application on each mount competes for the same exclusive creation.
(set -C; printf A > "$a/winner") 2>/dev/null &
first=$!
(set -C; printf B > "$b/winner") 2>/dev/null &
second=$!
wins=0
if wait "$first"; then wins=$((wins+1)); fi
if wait "$second"; then wins=$((wins+1)); fi
test "$wins" = 1
test "$(cat "$a/winner")" = "$(cat "$b/winner")"
dd if=/dev/urandom of="$work/data" bs=32768 count=9 2>/dev/null
cat "$work/data" > "$a/blob"
cmp "$work/data" "$b/blob"
"$bin" sync "$api"
echo "PulsarFS FUSE smoke test passed"
