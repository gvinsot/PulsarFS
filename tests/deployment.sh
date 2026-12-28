#!/bin/sh
# Validate an installation by `pulsarfs-node` on an isolated test Swarm. It
# stops processes and restarts machines. Never run it on a real cluster.
# Guide: docs/testing.md
set -eu
usage() {
    cat >&2 <<'E'
Usage: sh tests/deployment.sh CONNECT STEP NODE...
CONNECT is an executable. `CONNECT NODE COMMAND` runs COMMAND as root there.
NODE is the name of a machine in PulsarFS and in Swarm, managers first.
The directory /root/site of each machine contains the files of the cluster.
STEP is one of
  install   Install again. Nothing may restart or change.
  move      Deploy a service and move it to another node.
  crash     Kill the connections, then the driver, on the node of the service.
  refuse    A stopped driver, or one of another cluster, provides no volume.
  rolling   Restart the machines one after the other, the last one first.
  together  Restart all machines at the same time.
  upgrade   Interrupt an upgrade to /root/pulsarfs-new, finish it, go back.
  secrets   Look for private keys in logs, images and public files.
  clean     Remove the service. Its volume stays.
E
    exit 2
}
[ "$#" -ge 5 ] || usage
connect=$1 step=$2
shift 2
nodes=$*
manager=$1
api=/var/lib/pulsarfs/instance/submit.sock
app=pulsarfs-check
volume=${app}_files
acknowledged=${TMPDIR:-/tmp}/$app-acknowledged

on() { "$connect" "$@"; }
fail() {
    echo "FAILED: $*" >&2
    exit 1
}

# Usage: until_true SECONDS WHAT COMMAND...
until_true() {
    limit=$(($(date +%s) + $1)) what=$2 begun=$(date +%s)
    shift 2
    until "$@"; do
        [ "$(date +%s)" -lt "$limit" ] || fail "no $what"
        sleep 2
    done
    echo "$what after $(($(date +%s) - begun)) s"
}

ready() { on "$1" 'pulsarfs-node status 2>&1' 2>/dev/null | grep -q ' state=ready ' &&
    on "$1" 'systemctl is-active --quiet pulsarfs-docker'; }
all_ready() { for name in $nodes; do ready "$name" || return 1; done; }

# The node of the only running and healthy container.
place() {
    on "$manager" "docker service ps -f desired-state=running --format '{{.Node}} {{.CurrentState}}' ${app}_counter" 2>/dev/null |
        awk '$2 == "Running" { print $1 }'
}
running() { [ -n "$(place)" ]; }
elsewhere() { new=$(place) && [ -n "$new" ] && [ "$new" != "$old" ]; }
starts() { on "$manager" "pulsarfs cat $api /.pulsarfs-docker/$volume/starts" 2>/dev/null | wc -l; }
more_starts() { [ "$(starts)" -gt "$count" ]; }

# Append one line. Only an acknowledged one has to stay. An error can mean
# that the result is unknown, so never repeat it with the same text.
write() {
    line=$step-$(date +%s%N)
    on "$1" "pulsarfs append $api /$app $line," 2>/dev/null || return 1
    echo "$line" >> "$acknowledged"
}
check_files() {
    until_true 60 "write" write "$manager"
    on "$manager" "pulsarfs cat $api /$app" | tr , '\n' > "$acknowledged.now"
    while read -r line; do
        [ "$(grep -cxF -- "$line" "$acknowledged.now")" = 1 ] || fail "lost or repeated: $line"
    done < "$acknowledged"
    rights=$(on "$manager" "for what in owner mode; do pulsarfs stat $api /.pulsarfs-docker/$volume \$what; done")
    [ "$(echo $rights)" = "1000:1000 700" ] || fail "rights $rights"
    echo "$(wc -l < "$acknowledged") acknowledged writes and the rights are intact"
}

case $step in
    install)
        facts='systemctl show -p Id,InvocationID "pulsarfs-tunnel@*" pulsarfs-instance pulsarfs-docker
            find /etc/pulsarfs /etc/systemd/system /usr/local/lib/pulsarfs -type f -o -type l | sort | xargs ls -ln --time-style=full-iso'
        for name in $nodes; do
            before=$(on "$name" "$facts")
            for _ in 1 2; do on "$name" "pulsarfs-node install /root/site $name" || fail "install on $name"; done
            [ "$(on "$name" "$facts")" = "$before" ] || fail "$name has changed"
        done
        ;;
    move)
        : > "$acknowledged"
        on "$manager" "pulsarfs create $api /$app || true"
        on "$manager" "docker stack deploy -c /root/service.yml $app"
        until_true 120 "service" running
        old=$(place) count=$(starts)
        on "$manager" "docker node update --availability drain $old >/dev/null"
        until_true 120 "service on another node" elsewhere
        until_true 60 "write of the service" more_starts
        on "$manager" "docker node update --availability active $old >/dev/null"
        echo "moved from $old to $new"
        check_files
        ;;
    crash)
        until_true 60 "service" running
        node=$(place) count=$(starts)
        on "$node" 'systemctl kill -s KILL "pulsarfs-tunnel@*.service"'
        until_true 60 "cluster without help" ready "$node"
        until_true 60 "write through $node" write "$node"
        on "$node" 'systemctl kill -s KILL pulsarfs-docker.service'
        until_true 90 "driver without help" ready "$node"
        on "$node" 'test "$(grep -c " /var/lib/pulsarfs/volumes " /proc/self/mounts)" = 1' || fail "a dead mount remains"
        until_true 180 "write of the service" more_starts
        check_files
        ;;
    refuse)
        until_true 60 "service" running
        for node in $nodes; do [ "$node" = "$(place)" ] || break; done
        use="docker run --rm --mount type=volume,source=$volume,target=/data,volume-driver=pulsarfs,volume-nocopy busybox:1.37 true"
        until_true 60 "volume on $node" on "$node" "$use"
        on "$node" 'systemctl stop pulsarfs-docker'
        ! on "$node" "timeout 60 $use" 2>/dev/null || fail "a volume without a driver"
        on "$node" 'test -z "$(ls -A /var/lib/pulsarfs/volumes)"' || fail "files below the mount point"
        # The same socket, but the name of another cluster.
        ! on "$node" 'timeout 40 pulsarfs docker --pool other /var/lib/pulsarfs/instance/pool /var/lib/pulsarfs/volumes 2>/dev/null' ||
            fail "a driver of another cluster"
        on "$node" 'test ! -e /run/docker/plugins/pulsarfs.sock' || fail "a socket of another cluster"
        ! on "$node" "timeout 60 $use" 2>/dev/null || fail "a volume of another cluster"
        unlabeled() { ! on "$manager" "docker node inspect -f '{{.Spec.Labels}}' $node" | grep -q pulsarfs; }
        until_true 150 "removal of the label of $node" unlabeled
        on "$node" 'systemctl start pulsarfs-docker'
        labeled() { ! unlabeled; }
        until_true 90 "label of $node" labeled
        check_files
        ;;
    rolling)
        until_true 60 "service" running
        reversed=""
        for node in $nodes; do reversed="$node $reversed"; done
        for node in $reversed; do
            boot=$(on "$node" 'cat /proc/sys/kernel/random/boot_id')
            on "$node" 'systemctl --no-block reboot' || true
            restarted() { now=$(on "$node" 'cat /proc/sys/kernel/random/boot_id' 2>/dev/null) && [ "$now" != "$boot" ]; }
            until_true 300 "restart of $node" restarted
            until_true 180 "cluster" all_ready
        done
        until_true 180 "service" running
        check_files
        ;;
    together)
        until_true 60 "service" running
        count=$(starts)
        for node in $nodes; do on "$node" 'systemctl --no-block reboot' || true; done
        sleep 15
        until_true 400 "cluster" all_ready
        until_true 240 "write of the service" more_starts
        until_true 60 "service" running
        check_files
        ;;
    upgrade)
        until_true 60 "service" running
        each() { for node in $nodes; do on "$node" "$1" || fail "$1 on $node"; done; }
        version() { on "$1" 'readlink /usr/local/lib/pulsarfs/current'; }
        old=$(version "$manager")
        for node in $nodes; do
            on "$node" "/usr/local/bin/pulsarfs-node install /root/site $node /root/pulsarfs-new"
        done
        write "$manager" || fail "the installation of a new version stops the old one"
        on "$manager" "docker service scale -d ${app}_counter=0"
        unused() { on "$1" "grep -qF '\"mounts\":[]' /var/lib/pulsarfs/volumes.state/state.json"; }
        for node in $nodes; do until_true 60 "free volume on $node" unused "$node"; done
        each 'pulsarfs-node stop'
        each 'pulsarfs-node backup'
        # Only the first machine has the new version when the others fail.
        on "$manager" 'pulsarfs-node start'
        second=$(echo $nodes | cut -d ' ' -f 2)
        boot=$(on "$second" 'cat /proc/sys/kernel/random/boot_id')
        on "$second" 'systemctl --no-block reboot' || true
        restarted() { now=$(on "$second" 'cat /proc/sys/kernel/random/boot_id' 2>/dev/null) && [ "$now" != "$boot" ]; }
        until_true 300 "restart of $second" restarted
        ! on "$second" 'systemctl is-active --quiet pulsarfs-instance' || fail "$second did not stay stopped"
        ! write "$manager" || fail "a write with one voter"
        each 'pulsarfs-node start'
        until_true 180 "new version" all_ready
        for node in $nodes; do [ "$(version "$node")" != "$old" ] || fail "$node has the old version"; done
        check_files

        each 'pulsarfs-node stop'
        each 'pulsarfs-node rollback'
        each 'pulsarfs-node start'
        until_true 180 "old version" all_ready
        for node in $nodes; do [ "$(version "$node")" = "$old" ] || fail "$node has the new version"; done
        on "$manager" "docker service scale -d ${app}_counter=1"
        until_true 180 "service" running
        check_files
        ;;
    secrets)
        for node in $nodes; do
            # Compare with the secret itself, not only with its header.
            on "$node" 'secret=$(sed -n 3p /etc/pulsarfs/ssh/id_ed25519)
                bad() { echo "$*"; exit 1; }
                test -n "$secret" || bad "no key"
                journalctl --no-pager | grep -qF -e "$secret" -e "BEGIN OPENSSH PRIVATE" && bad journal
                grep -rqF -e "$secret" -e "BEGIN OPENSSH PRIVATE" /root/site /etc/systemd/system /usr/local/lib/pulsarfs && bad files
                for image in $(docker image ls -q); do docker save "$image" | grep -aqF "$secret" && bad image; done
                test "$(stat -c "%a %U" /etc/pulsarfs/ssh/id_ed25519)" = "600 pulsarfs" || bad "rights of the key"
                test "$(stat -c "%a %U" /var/lib/pulsarfs/instance)" = "700 pulsarfs" || bad "rights of the instance"
                runuser -u pulsarfs-ssh -- cat /etc/pulsarfs/ssh/id_ed25519 >/dev/null 2>&1 && bad "key readable"
                runuser -u pulsarfs-ssh -- ls /var/lib/pulsarfs/instance >/dev/null 2>&1 && bad "instance readable"
                true' ||
                fail "a secret on $node"
        done
        ;;
    clean)
        on "$manager" "docker stack rm $app"
        ;;
    *) usage ;;
esac
echo "PulsarFS deployment check passed: $step"
