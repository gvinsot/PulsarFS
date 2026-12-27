#!/bin/sh
# Run on a Linux Swarm manager with the driver on the manager and both test nodes.
set -eu
if [ "$#" -ne 2 ]; then
    echo "Usage: sh tests/swarm.sh FIRST_NODE SECOND_NODE" >&2
    exit 2
fi
first=$(docker node inspect -f '{{.ID}}' "$1")
second=$(docker node inspect -f '{{.ID}}' "$2")
test -n "$first" && test -n "$second" && test "$first" != "$second" || {
    echo "Select two different nodes" >&2
    exit 2
}
name=pulsarfs-test-$(cat /proc/sys/kernel/random/uuid)

wait_for_task() {
    n=0
    while [ "$n" -lt 60 ]; do
        task=$(docker service ps --filter "node=$1" --no-trunc -q "$name" | head -n 1)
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
    docker service ps --no-trunc "$name" >&2
    return 1
}

docker service create --detach --no-resolve-image --name "$name" \
    --constraint "node.id==$first" --restart-condition none \
    --mount "type=volume,source=$name,target=/data,volume-driver=pulsarfs,volume-nocopy,volume-opt=size=8M,volume-opt=inodes=100" \
    --env "TOKEN=$name" --env STEP=write busybox:1.37 sh -ec '
        # Each container must see the limits of its own volume.
        test "$(stat -f -c "%b %s %c" /data)" = "2048 4096 100"
        if [ "$STEP" = write ]; then
            echo "$TOKEN" > /data/probe
        else
            test "$(cat /data/probe)" = "$TOKEN"
            rm /data/probe
        fi'
trap 'docker service rm "$name" >/dev/null || true' EXIT
trap 'exit 1' INT TERM
wait_for_task "$first"
test "$(docker volume inspect -f '{{.Driver}}/{{.Scope}}' "$name")" = pulsarfs/global

docker service update --detach --constraint-rm "node.id==$first" \
    --constraint-add "node.id==$second" --env-add STEP=read "$name"
wait_for_task "$second"
docker service rm "$name"
trap - EXIT
# Swarm releases references asynchronously after removing the service.
n=0
until docker volume rm "$name" >/dev/null 2>&1; do
    n=$((n + 1))
    if [ "$n" -ge 20 ]; then echo "Could not remove $name" >&2; exit 1; fi
    sleep 1
done
echo "PulsarFS Swarm volume test passed"
