# Automatic recovery

[Documentation](README.md) / [Project](../README.md)

With automatic recovery, PulsarFS keeps two copies and an arbiter on suitable hosts. If a host
fails or you evacuate it, the primary gives its role to a reserve. All
hosts run the same command, whatever their current role is. The arbiter is
the witness of an [elected pair](high-availability.md).

## Start a cluster

Use [one instance per machine](cluster.md#start-an-instance), and add one line to the
[host list](cluster.md#list-the-machines) **before the first start**:

```text
recovery=automatic lost=30s
m1  roles=data,witness  domain=rack-1
m2  roles=data,witness  domain=rack-2
m3  roles=witness       domain=rack-3
m4  roles=data,witness  domain=rack-4
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `lost` | `30s` | Silence after which a host loses its role, at least `5s` |
| `stable` | `10s` | Time without interruption before a host gets a role. Each interruption in the last 10 minutes doubles it, up to 64 times. |
| `reserve` | `64M` | Free space that a new copy needs in addition to twice the size of the files |
| `preload` | off | Send the latest changes to the best reserve this often, for example `10m`. A loss then only needs the missing changes. |

A majority chooses the first three hosts, [as with fixed roles](cluster.md#how-the-first-roles-are-chosen).
After that, the voters and the primary decide alone. To add a machine, add its line on
all machines and start its instance. The line `recovery` only applies to a new cluster. Without it, roles
stay in place, and you can use [manual replacement](replace-host.md) and
[standbys](cluster.md#prepare-a-reserve).

**All hosts listed with `data` must be trustworthy**, because each of them can become primary.
Other machines can use all files, but cannot vote, replicate or evacuate a host.
Clients never send a request to a host that may only be arbiter, even if it claims to be primary.
The arbiter must still be a machine that you control: as in every elected pair, a voter that lies can help
to elect a second primary.

`preload` sends data at full speed, and a [compaction](storage.md#compact-the-journals)
makes the next transfer complete again. The reserve never confirms changes.

## Connect clients

Give the file `pool` in the directory of the local instance to mounts and to the
[Docker driver](docker-swarm.md). They find the primary on any host, also on
hosts that you add later. Stacks do not change.

```sh
pulsarfs mount --pool prod /srv/pulsarfs/pool /mnt/files
```

The socket `submit.sock` of each instance also follows the primary. `a.sock` and `b.sock` lead to the
two copies, so [`mount --ha`](cluster.md#start-an-instance) works as well.

## What happens after a failure

| Lost | Writes | Replacement |
| --- | --- | --- |
| Arbiter | Continue. Both copies are a majority. | Another host becomes arbiter. No files are copied. |
| Replica | Wait, or continue in [degraded mode](ha-recovery.md#continue-with-one-copy) | A reserve receives the missing data, verifies it, and then replaces the copy. |
| Primary | The other copy is elected first, then as above | As above |
| Two of the three | Stop | None. Two of the current three must be online for any change. |

The primary prefers a reserve in another failure domain, then a host with few
interruptions and the most recent copy. If only the arbiter can hold a copy, it
receives the files first. In one change, it then gets the vote of the copy and loses the one of the arbiter.
Another host becomes arbiter immediately afterwards, so this needs a fourth host. No host ever has two votes.

If the lost host returns before its replacement is complete, it keeps its role.
Later, it is a reserve and does not take the role back. Its copy is updated
if it is needed again. If its history is different, the host keeps the
old copy in `copy.kept-TIME` in its storage directory (`member` for an instance). Check it with
[`diagnose`](ha-recovery.md#examine-a-different-history) and delete it yourself.

Without a suitable reserve, `pulsarfs cluster` shows the missing role and
the reason. Add a line for a new host on all machines and start its instance.
A list without a current holder, or without the right to its role, does not take the role away. Evacuate
the host first. Until then, instances keep the last complete list for their services and mounts.

A host that lost its directory gets a new identity and is an empty reserve,
also if it returns before `lost`. You do not need to authorize this identity, unless the
list has an `id` for the host.

```sh
pulsarfs cluster /srv/pulsarfs/cluster.sock
pulsarfs roles /srv/pulsarfs/submit.sock
# composition: term=1 version=5 confirmed=yes
# seat a: host=m1 state=local vote=yes
# seat b: host=m4 state=online vote=yes
# seat arbiter: host=m3 state=online vote=yes
# reserve: host=m2 state=online
# local: copy=primary arbiter=reserve
```

## Evacuate a host

Run these commands on a machine that is listed with `data`. [Others may not](cluster.md#what-each-machine-may-do).

```sh
pulsarfs evacuate /srv/pulsarfs/submit.sock m1
pulsarfs readmit /srv/pulsarfs/submit.sock m1
```

The new copy is prepared while both old ones continue. Writes only stop for the
last changes and, if the host is the primary, for an election. During this
time, clients can get `EROFS`. The host gets no role until you run `readmit`. Wait
until `pulsarfs cluster` shows `role=evacuated` for it before you stop it.

## Durations

`cargo test --locked --test pool -- --nocapture` measures the two durations separately.
These examples are from one computer with small files in memory and `lost` set to 6 seconds.

| Event | Writes interrupted | Two copies and arbiter again |
| --- | --- | --- |
| Arbiter lost | below 0.1 s | 6 s |
| Replica lost, strict mode | 6 s | 6 s |
| Primary lost, strict mode | 12 s | 12 s |
| Arbiter or replica evacuated | below 0.1 s | 0.2 s |
| Primary evacuated | 0.2 s | 2 s |

With the default, add 24 seconds after a loss. Add the time to copy and verify the files.

## How a role moves

The composition names the holder of each role by a random identifier. All
three voters store it with their vote. It has a term and a version, and follows the rules of
[logless reconfiguration](https://arxiv.org/abs/2102.11960):

1. Only the elected primary changes the composition, one role at a time, after
   a majority has stored the current one.
2. The new holder replaces the old one without a vote. Both other voters must agree.
   From then on, the old holder has no rights.
3. The old holder confirms that it knows, or its last promise expires after five seconds.
4. A new copy receives and verifies all confirmed changes. A new arbiter receives
   the last proof. Only then a majority gives the new holder its vote.
   If the arbiter becomes a copy, the same change takes away its seat as arbiter.

A voter refuses candidates that know an older composition. Reserves have no vote, so any
number of them cannot elect a primary. After an interruption, the next primary
continues from the stored composition.

## Limits

- **Between steps 2 and 4, both remaining voters are necessary.** This takes milliseconds,
  unless the new copy stops in between. If one of the voters is lost then, changes stop until it returns.
- After the loss of two holders, restore one of them with its directory, or keep all
  directories for manual recovery. Never run `form` again: it would start a second history.
- Roles do not move back to improve the distribution. Evacuate a host for this.
- [`replace`](ha-recovery.md#replace-a-lost-disk) and
  [`reconfigure`](ha-recovery.md#move-a-voter-to-another-host) are for fixed roles. Here, stop the
  host, rename its directory and start it again.
- The [assumptions](ha-recovery.md#storage-quorum-and-fencing) about clocks, disks and private tunnels also apply here.

## Without instances

`pulsarfs host` is the service that an instance runs for you. You can use it directly
to manage the sockets yourself or to convert a pair. List all hosts in a file:

```text
# HOST    DOMAIN  ROLES         PATH                     [FREE]
machine-a rack-1  data,arbiter  /run/pulsarfs/machine-a
machine-b rack-2  data,arbiter  /run/pulsarfs/machine-b
machine-c rack-3  arbiter       /run/pulsarfs/machine-c
set lost 30s
```

`PATH` contains the forwarded sockets `peer.sock`, `witness.sock` and `api.sock` of that host. Relative
paths start at the directory of the file. The settings are the same as above. Mounts use
this file directly, so evacuate a host before you remove its line or its role `data`. To try this on one computer, run

```sh
lab=$(mktemp -d)
for host in h1 h2 h3 h4; do
  echo "$host $host data,arbiter $host"
done > "$lab/pool"
for host in h1 h2 h3 h4; do
  pulsarfs host "$lab/$host" test "$host" "$lab/pool" &
done
sleep 2
pulsarfs form "$lab/h1/api.sock"
sleep 15
pulsarfs roles "$lab/h1/api.sock"
```

**Run `form` once in the life of a pool, on one host.** This host becomes the first
copy. It then adds an arbiter and a second copy from the list. Changes are possible
once `status` shows `copies=2`. Other hosts never start a pool by themselves.

### Convert a pair

Upgrade and stop all three services as for [a move](ha-recovery.md#move-a-voter-to-another-host), with
`copies=2` before. Back up the directories. Move the directory of one copy to `copy` in the storage
directory of its host, with mode `0700`. Start `pulsarfs host` on all hosts, and run
`form` on this one. To save a transfer, also move the other copy in this way. You
can also start a reserve from a checkpoint: run
[`prepare`](ha-recovery.md#replace-a-lost-disk) with the `copy` directory before the
first start. A directory of a pool cannot be used in a pair again.
