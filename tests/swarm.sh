#!/bin/sh
# Run on a Linux Swarm manager with the driver on the manager and both test nodes.
set -eu
if [ "$#" -ne 2 ] && [ "$#" -ne 3 ]; then
    echo "Usage: sh tests/swarm.sh FIRST_NODE SECOND_NODE [OUTAGE_HOOK]" >&2
    exit 2
fi
hook=${3:-}
outage=no
if [ -n "$hook" ] && [ ! -x "$hook" ]; then
    echo "Expected an executable outage hook" >&2
    exit 2
fi
first=$(docker node inspect -f '{{.ID}}' "$1")
second=$(docker node inspect -f '{{.ID}}' "$2")
test -n "$first" && test -n "$second" && test "$first" != "$second" || {
    echo "Select two different nodes" >&2
    exit 2
}
name=pulsarfs-test-$(cat /proc/sys/kernel/random/uuid)
services=""

cleanup() {
    if [ "$outage" = yes ]; then "$hook" restore || echo "Restore failed" >&2; fi
    for service in $services; do docker service rm "$service" >/dev/null || true; done
}
trap cleanup EXIT
trap 'exit 1' INT TERM

# Usage: wait_for_task SERVICE NODE
wait_for_task() {
    n=0
    while [ "$n" -lt 60 ]; do
        task=$(docker service ps --filter "node=$2" --no-trunc -q "$1" | head -n 1)
        if [ -n "$task" ]; then
            state=$(docker inspect --type task -f '{{.Status.State}}' "$task")
            case "$state" in
                complete) return 0 ;;
                failed|rejected) break ;;
            esac
        fi
        n=$((n + 1))
        sleep 1
    done
    docker service ps --no-trunc "$1" >&2
    docker service logs "$1" >&2 || true
    return 1
}

# Usage: run SERVICE NODE USER STEP
run() {
    services="$services $1"
    docker service create --detach --no-resolve-image --name "$1" \
        --constraint "node.id==$2" --restart-condition none \
        --user "$3" --cap-drop ALL \
        --mount "type=volume,source=$name,target=/data,volume-driver=pulsarfs,volume-nocopy,volume-opt=size=8M,volume-opt=inodes=100,volume-opt=uid=1000,volume-opt=gid=1000,volume-opt=mode=0755" \
        --env "TOKEN=$name" --env "STEP=$4" busybox:1.37 sh -exc '
            # Each container must see the limits of its own volume.
            test "$(stat -f -c "%b %s %c" /data)" = "2048 4096 100"
            test "$(stat -c "%u:%g %a" /data)" = "1000:1000 755"
            if [ "$STEP" = write ]; then
                umask 077
                echo "$TOKEN" > /data/probe
            fi
            # Also proves that another user reaches the volume, so that only
            # the permissions of the file can refuse access below.
            test "$(stat -c "%u:%g %a" /data/probe)" = "1000:1000 600"
            case "$STEP" in
                write) ;;
                readonly)
                    test "$(cat /data/probe)" = "$TOKEN"
                    if (echo bad >> /data/probe); then exit 1; fi
                    test "$(cat /data/probe)" = "$TOKEN"
                    ;;
                move)
                    test "$(cat /data/probe)" = "$TOKEN"
                    echo moved >> /data/probe
                    test "$(stat -c "%u:%g %a" /data/probe)" = "1000:1000 600"
                    ;;
                refuse)
                    if (cat /data/probe); then exit 1; fi
                    if (echo bad >> /data/probe); then exit 1; fi
                    if (echo bad > /data/other); then exit 1; fi
                    if chmod 666 /data/probe; then exit 1; fi
                    if rm -f /data/probe; then exit 1; fi
                    ;;
                remove)
                    test "$(cat /data/probe)" = "$(printf "%s\nmoved" "$TOKEN")"
                    rm /data/probe
                    ;;
                *) exit 1 ;;
            esac'
    wait_for_task "$1" "$2"
}

run "$name" "$first" 1000:1000 write
test "$(docker volume inspect -f '{{.Driver}}/{{.Scope}}' "$name")" = pulsarfs/global
rights=$(docker volume inspect -f '{{.Status.uid}}:{{.Status.gid}} {{.Status.mode}}' "$name")
test "$rights" = "1000:1000 0755"
# The volume directory and the one file containing the token and a newline.
usage=$(docker volume inspect -f '{{.Status.bytes}}/{{.Status.inodes}}/{{json .Status.max_bytes}}/{{.Status.max_inodes}}/{{.Status.shared_quota}}' "$name")
test "$usage" = "$((${#name} + 1))/2/8388608/100/false"
run "$name-a" "$first" 2000:2000 refuse

# On an isolated HA pair the hook stops the primary and its client
# tunnel. The same service must reach the confirmed volume on a new node.
step=move
if [ -n "$hook" ]; then
    outage=yes
    "$hook" stop
    step=readonly
fi
docker service update --detach --constraint-rm "node.id==$first" \
    --constraint-add "node.id==$second" --env-add "STEP=$step" "$name"
wait_for_task "$name" "$second"
if [ "$outage" = yes ]; then
    "$hook" restore
    outage=no
    run "$name-resumed" "$second" 1000:1000 move
fi
run "$name-b" "$second" 2000:2000 refuse
run "$name-c" "$first" 1000:1000 remove

for service in $services; do docker service rm "$service"; done
services=""
# Swarm releases references asynchronously after removing the services.
n=0
until docker volume rm "$name" >/dev/null 2>&1; do
    n=$((n + 1))
    if [ "$n" -ge 20 ]; then echo "Could not remove $name" >&2; exit 1; fi
    sleep 1
done
echo "PulsarFS Swarm volume test passed"
