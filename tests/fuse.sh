#!/bin/sh
# Usage: sh tests/fuse.sh [path-to-pulsarfs]. Requires a real Linux FUSE device.
# Run it as root to include the test with several users.
set -eu
bin=${1:-target/debug/pulsarfs}
work=$(mktemp -d)
a="$work/a"
b="$work/b"
api="$work/primary/api.sock"
pids=""
mounts=""

mounted() {
    awk -v dir="$1" '$2 == dir {found=1} END {exit !found}' /proc/mounts
}

cleanup() {
    for dir in "$a" "$b"; do
        if mounted "$dir"; then
            if command -v fusermount3 >/dev/null; then fusermount3 -u "$dir"; else umount "$dir"; fi
        fi
    done
    for pid in $mounts; do wait "$pid" || true; done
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
primary=$!
pids="$pids $primary"
wait_for test -S "$api"
for dir in "$a" "$b"; do
    "$bin" mount "$api" "$dir" &
    mounts="$mounts $!"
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
# Create the link on one mount, then change it through the other.
ln "$a/docs/note" "$a/alias"
test "$(stat -c '%i %h' "$b/alias")" = "$(stat -c %i "$a/docs/note") 2"
chmod 640 "$b/alias"
test "$(stat -c %a "$a/docs/note")" = 640
printf q >> "$b/alias"
test "$(cat "$a/docs/note")" = aZpq
"$bin" compact "$api"
rm "$b/alias"
test "$(stat -c %h "$a/docs/note")" = 1
test ! -e "$a/alias"
mv "$b/docs/note" "$b/moved"
test ! -e "$a/docs/note"
rmdir "$a/docs"
test "$(ls "$b")" = moved
exec 3< "$a/moved"
rm "$b/moved"
printf new > "$b/moved"
# Dropping old digests must not invalidate open files on either mount.
"$bin" compact "$api" --keep-digests 1
test "$(cat <&3)" = aZpq
exec 3<&-
test "$(cat "$a/moved")" = new
# Each mount resolves the same relative target in its own directory tree.
mkdir "$a/links"
ln -s ../moved "$a/links/current"
test -L "$b/links/current"
test "$(readlink "$b/links/current")" = ../moved
test "$(stat -c '%s %a' "$b/links/current")" = "8 777"
"$bin" symlink "$api" links /shortcut
printf '!' >> "$b/shortcut/current"
test "$(cat "$a/moved")" = 'new!'
mv "$a/moved" "$a/renamed"
test -L "$b/links/current"
test ! -e "$b/links/current"
"$bin" compact "$api"
test "$("$bin" readlink "$api" /shortcut/current)" = ../moved
mv "$b/renamed" "$b/moved"
test "$(cat "$a/shortcut/current")" = 'new!'
rm "$a/shortcut" "$b/links/current"
rmdir "$a/links"
test "$(cat "$b/moved")" = 'new!'
ln "$a/moved" "$a/lock-alias"
python3 -S "$(dirname "$0")/locks.py" "$a/moved" "$b/lock-alias" "$work/replica/replica.sock"
rm "$b/lock-alias"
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

# Sparse allocation, data extents and deallocation across mounts.
truncate -s 12288 "$a/sparse"
test "$(stat -c '%s %b' "$b/sparse")" = "12288 0"
printf xy | dd of="$b/sparse" bs=1 seek=8191 conv=notrunc 2>/dev/null
test "$(stat -c '%s %b' "$a/sparse")" = "12288 16"
if command -v python3 >/dev/null; then
    python3 -S - "$a/sparse" <<'PY'
import os, sys
with open(sys.argv[1], "rb", buffering=0) as f:
    assert f.seek(0, os.SEEK_DATA) == 4096
    assert f.seek(4096, os.SEEK_HOLE) == 12288
PY
fi
fallocate --punch-hole --offset 4096 --length 4096 "$a/sparse"
test "$(stat -c '%s %b' "$b/sparse")" = "12288 8"
truncate -s 12288 "$work/expected"
printf y | dd of="$work/expected" bs=1 seek=8192 conv=notrunc 2>/dev/null
cmp "$work/expected" "$b/sparse"

# Fill the volume, delete the file on B while A has it open, then reuse the
# space on B after the last close. Close is asynchronous, so allow a delay.
rm "$a/blob" "$a/sparse"
quota() { "$bin" quota "$api"; }
no_unlinked() { quota | grep -q ' unlinked_bytes=0 unlinked_inodes=0$'; }
wait_for no_unlinked
before=$(quota)
free=$((67108864 - $(echo "$before" | sed 's/bytes=\([0-9]*\) .*/\1/')))
for cycle in 1 2 3; do
    head -c "$free" /dev/urandom > "$work/data"
    cat "$work/data" > "$b/big"
    exec 3< "$a/big"
    exec 4< "$a/big"
    rm "$b/big"
    if [ "$cycle" = 2 ]; then
        # A restarted primary must wait for both mounts to report open files.
        kill "$primary"
        wait "$primary" || true
        "$bin" primary "$work/primary" smoke "$work/replica/replica.sock" 3<&- 4<&- &
        primary=$!
        pids="$pids $primary"
        wait_for "$bin" sync "$api"
    fi
    exec 4<&-
    cmp "$work/data" - <&3
    quota | grep -q " unlinked_bytes=$free unlinked_inodes=1$"
    exec 3<&-
    if [ "$cycle" = 2 ]; then
        n=0
        until no_unlinked; do
            n=$((n + 1))
            if [ "$n" -gt 90 ]; then echo "Space was not freed" >&2; exit 1; fi
            sleep 1
        done
    else
        wait_for no_unlinked
    fi
    test "$(quota)" = "$before"
done

# Each volume has its own space, visible through both mounts.
"$bin" volume "$api" /small 1M 1000
"$bin" volume "$api" /large 1G 20000
for dir in "$a" "$b"; do
    test "$(stat -f -c '%b %f %c %d' "$dir/small")" = "256 256 1000 999"
    test "$(stat -f -c '%b %f %c %d' "$dir/large")" = "262144 262144 20000 19999"
done
i=0
while [ "$i" -lt 999 ]; do : > "$a/small/file-$i"; i=$((i + 1)); done
if (: > "$b/small/extra") 2>/dev/null; then echo "Inode limit ignored" >&2; exit 1; fi
head -c 1048576 /dev/zero > "$b/small/file-0"
if (echo x > "$a/small/file-1") 2>/dev/null; then echo "Byte limit ignored" >&2; exit 1; fi
cat "$work/data" > "$b/large/blob"
cmp "$work/data" "$a/large/blob"
test "$(stat -f -c '%f %d' "$b/small")" = "0 0"
mv "$a/small/file-2" "$a/large/moved" # Copies across the volume boundary.
test -f "$b/large/moved" && test ! -e "$b/small/file-2"
"$bin" compact "$api"
test "$(find "$b/small" -type f | wc -l)" -eq 998
# Deletion while reading a directory with several pages must not skip names.
rm -r "$a/small"
test ! -e "$b/small"

# Owners and modes are the same on both mounts, and Linux enforces them there.
if [ "$(id -u)" = 0 ]; then
    as() { # Usage: as ID COMMAND...
        id=$1
        shift
        setpriv --reuid "$id" --regid "$id" --clear-groups "$@"
    }
    refused() {
        if as 2000 "$@" 2>/dev/null; then echo "Not refused: $*" >&2; exit 1; fi
    }
    chmod 711 "$work"
    chmod 755 "$a"
    mkdir "$a/app"
    chown 1000:1000 "$a/app"
    chmod 755 "$b/app"
    as 1000 sh -c 'umask 077; echo one > "$1"' sh "$a/app/private"
    as 1000 sh -c 'echo two >> "$1"' sh "$b/app/private"
    for dir in "$a" "$b"; do
        test "$(as 2000 stat -c '%u:%g %a' "$dir/app/private")" = "1000:1000 600"
        test "$(as 1000 cat "$dir/app/private")" = "$(printf 'one\ntwo')"
        refused cat "$dir/app/private"
        refused sh -c 'echo bad >> "$1"' sh "$dir/app/private"
        refused rm -f "$dir/app/private"
        refused touch "$dir/app/other"
        refused chmod 666 "$dir/app/private"
        refused chown 2000 "$dir/app/private"
    done
    # A change on one mount applies to the next access on the other.
    as 1000 chmod 644 "$a/app/private"
    as 2000 cat "$b/app/private" >/dev/null
    as 1000 chmod 600 "$b/app/private"
    refused cat "$a/app/private"
    # Sticky and set-group-ID directories.
    mkdir "$a/shared"
    chown 0:3000 "$a/shared"
    chmod 3777 "$a/shared"
    as 1000 touch "$b/shared/file"
    test "$(stat -c '%u:%g' "$a/shared/file")" = 1000:3000
    refused rm -f "$a/shared/file"
    as 1000 rm "$a/shared/file"
else
    echo "Skipped the test with several users: not root"
fi
"$bin" sync "$api"
echo "PulsarFS FUSE smoke test passed"
