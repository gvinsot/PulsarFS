# Embedded in the binary. Run as the dedicated PulsarFS user, locally or
# through an authenticated SSH connection. Arguments are single shell words.
set -eu
umask 077
fail() { echo "$*" >&2; exit 1; }
action=$1
root=$2
shift 2
[ ! -L "$root" ] && [ "$(realpath -m "$root")" = "$root" ] || fail "ambiguous path $root"
base=$root
if [ ! -e "$root" ]; then base=$(dirname "$root"); fi
[ -d "$base" ] && [ -w "$base" ] || fail "missing or unwritable directory $base"
machine=$(cat /etc/machine-id)
uuid=$(findmnt -rn -o UUID -T "$base" | tr A-Z a-z)
[ -n "$uuid" ] || fail "no filesystem UUID for $base"
systemctl --user show-environment >/dev/null
case "$action" in
    inspect|target)
        disk=none
        kind=fresh
        credit=0
        if [ "$action" = inspect ] && [ "$#" -gt 0 ]; then
            [ "$(pulsarfs check-voter "$root/witness.sock")" = "$1" ] || fail "wrong witness"
        fi
        if [ "$action" = target ]; then
            if [ -e "$root" ]; then
                [ "$(stat -c %u:%a "$root")" = "$(id -u):700" ] || fail "target must be private"
                if [ -n "$(ls -A "$root")" ]; then
                    [ -f "$root/owner" ] && [ ! -L "$root/owner" ] || fail "foreign contents on target $root"
                    owner=$(cat "$root/owner")
                    if [ "$owner" = "$2" ]; then
                        kind=standby
                    elif [ "$owner" != "$1" ]; then
                        fail "foreign contents on target $root"
                    fi
                    if [ -f "$root/disk" ]; then
                        disk=$(cat "$root/disk")
                        if [ "$kind" = standby ]; then
                            [ -f "$root/node/standby" ] || fail "missing registration"
                        else
                            [ -f "$root/node/mandate" ] || fail "missing target ballot"
                            credit=$(du -sB1 "$root/node" | awk '{print $1}')
                        fi
                    fi
                fi
            fi
            command -v sha256sum >/dev/null
            command -v flock >/dev/null
        fi
        printf '%s %s %s %s %s %s ' "$machine" "$uuid" "$(uname -m)" "$disk" "$credit" "$kind"
        df -PB1 "$base" | awk 'END {print $4}'
        exit;;
esac

# Never overwrite another unit. On a retry, enable the identical unit again.
unit() {
    units=$HOME/.config/systemd/user
    mkdir -p "$units"
    name=pulsarfs-$1.service
    file=$units/$name
    tmp=$(mktemp "$units/.pulsarfs.XXXXXXXX")
    cat >"$tmp" <<UNIT
[Unit]
Description=PulsarFS $1
StartLimitIntervalSec=0
[Service]
UMask=0077
ExecStart=$2
Restart=always
RestartSec=3
[Install]
WantedBy=default.target
UNIT
    if ! ln "$tmp" "$file" 2>/dev/null; then
        [ ! -L "$file" ] && cmp -s "$tmp" "$file" || fail "conflicting unit $file"
    fi
    rm "$tmp"
    systemctl --user daemon-reload
    systemctl --user enable --now "$name" >&2
}

case "$action" in
    prepare|resume|reserve)
        owner=$1 pair=$2 slot=$3 checksum=$4
        [ "$machine" = "$5" ] && [ "$uuid" = "$6" ] || fail "target changed"
        if [ ! -d "$root" ]; then mkdir "$root"; fi
        cd "$root"
        exec 9<.
        flock -n 9 || fail "target busy"
        [ "$(stat -c %u:%a .)" = "$(id -u):700" ] || fail "insecure target"
        if [ -z "$(ls -A)" ]; then
            printf '%s\n' "$owner" >owner
            sync owner . ..
        fi
        [ -f owner ] && [ "$(cat owner)" = "$owner" ] || fail "foreign target"
        for entry in * .[!.]* ..?*; do
            [ ! -L "$entry" ] || fail "unexpected symlink"
            [ -e "$entry" ] || continue
            case "$entry" in
                peer|witness|a-peer.sock|b-peer.sock) [ -S "$entry" ] || fail "foreign socket path $entry";;
                node) [ -d node ] && [ "$(stat -c %d node)" = "$(stat -c %d .)" ] ||
                    fail "unexpected target filesystem";;
                owner|pulsarfs|binary.tmp|disk|disk.tmp)
                    [ -f "$entry" ] && [ "$(stat -c %h "$entry")" = 1 ] ||
                        fail "unexpected target file $entry";;
                *) fail "unexpected target entry $entry";;
            esac
        done
        if [ "$action" = resume ]; then
            [ "$(cat disk)" = "$7" ] || fail "target disk changed"
            if [ "$slot" = standby ]; then
                [ -f node/standby ] || fail "missing registration"
            else
                [ -f node/mandate ] || fail "missing target ballot"
            fi
            printf '%s  pulsarfs\n' "$checksum" | sha256sum -c - >&2
            cat disk
            exit
        fi
        cat >binary.tmp
        printf '%s  binary.tmp\n' "$checksum" | sha256sum -c - >&2
        chmod 700 binary.tmp
        ./binary.tmp --help >/dev/null
        if [ -e pulsarfs ]; then
            cmp -s binary.tmp pulsarfs || fail "incompatible existing executable"
            rm binary.tmp
        else
            mv binary.tmp pulsarfs
        fi
        if [ "$action" = reserve ]; then
            ./pulsarfs standby init node "$pair" "$7" >disk.tmp
            if [ -e disk ]; then cmp -s disk.tmp disk || fail "standby disk changed"; fi
            mv disk.tmp disk
            sync disk pulsarfs .
            cat disk
            exit
        fi
        if [ ! -e disk ]; then
            ./pulsarfs prepare node "$pair" "$slot" >disk.tmp
            mv disk.tmp disk
            sync disk pulsarfs .
        fi
        [ -f node/mandate ] || fail "missing target ballot"
        cat disk;;
    forward)
        disk=$1 dest=$2 remote=$3 kind=$4
        # A promoted standby keeps its public sockets above the volume.
        sockets=${5:-$root}
        dir=$root/.ha/$disk
        [ ! -L "$root/.ha" ] && [ ! -L "$dir" ] || fail "ambiguous route directory"
        mkdir -p "$dir"
        for path in "$dir/peer" "$dir/api"; do
            [ ! -L "$path" ] && { [ ! -e "$path" ] || [ -S "$path" ]; } ||
                fail "foreign forward path $path"
        done
        ssh="ssh -NT -oBatchMode=yes -oStrictHostKeyChecking=yes -oExitOnForwardFailure=yes -oStreamLocalBindUnlink=yes -oServerAliveInterval=3 -oServerAliveCountMax=2"
        if [ "$kind" = preload ]; then
            # This route is disposable. During replacement the survivor
            # provides a separate, independently verified peer connection.
            unit "preload-$disk" "$ssh -R $remote/$6-peer.sock:$sockets/peer.sock -R $remote/$7-peer.sock:$root/.ha/peer $dest"
            exit
        fi
        if [ "$kind" = peer ]; then
            ssh="$ssh -L $dir/peer:$remote/node/peer.sock"
        fi
        unit "$kind-$disk" "$ssh -L $dir/api:$remote/node/api.sock -R $remote/$kind:$sockets/$kind.sock $dest";;
    register)
        cd "$root"
        [ "$(cat disk)" = "$1" ] || fail "standby disk changed"
        tries=20
        until [ -S a-peer.sock ] && [ -S b-peer.sock ] && [ -S witness ]; do
            tries=$((tries - 1))
            [ "$tries" -gt 0 ] || fail "missing standby route"
            sleep 1
        done
        [ "$(./pulsarfs standby register node)" = "$1" ] || fail "registration failed"
        unit "node-$1" "$root/pulsarfs standby run $root/node"
        tries=20
        until ./pulsarfs standby check node; do
            tries=$((tries - 1))
            [ "$tries" -gt 0 ] || fail "standby unavailable"
            sleep 1
        done;;
    check)
        cd "$root"
        [ "$(cat disk)" = "$1" ] || fail "standby disk changed"
        ./pulsarfs standby check node;;
    retire)
        systemctl --user disable --now "pulsarfs-$1-$2.service" >&2;;
    start)
        disk=$1 pair=$2 slot=$3 source=$4 witness=$5
        cd "$root"
        [ "$(cat disk)" = "$disk" ] || fail "target disk changed"
        # Test both reverse paths before the primary revokes anything.
        for endpoint in peer witness; do
            expected=$source
            if [ "$endpoint" = witness ]; then expected=$witness; fi
            tries=20
            until [ "$(./pulsarfs check-voter "$endpoint" 2>/dev/null)" = "$expected" ]; do
                tries=$((tries - 1))
                [ "$tries" -gt 0 ] || fail "wrong or unreachable $endpoint"
                sleep 1
            done
        done
        if [ "$slot" = standby ]; then
            unit "node-$disk" "$root/pulsarfs standby run $root/node"
            if [ ! -e node/assigned ]; then ./pulsarfs standby check node >&2; fi
        else
            unit "node-$disk" "$root/pulsarfs node $root/node $pair $slot $root/peer $root/witness"
        fi;;
    publish)
        disk=$1 slot=$2
        cd "$root/.ha"
        case "$(pulsarfs status "$disk/api")" in
            *" disk=$disk "*) ;;
            *) fail "wrong or missing witness API forward";;
        esac
        [ ! -e "$slot.api" ] || [ -L "$slot.api" ] || fail "foreign API path"
        if [ -L "$disk.next" ]; then rm "$disk.next"; fi
        ln -s "$disk/api" "$disk.next"
        mv -Tf "$disk.next" "$slot.api"
        sync .;;
    *) fail "unknown preparation step";;
esac
