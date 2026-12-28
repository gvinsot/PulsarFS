# One instance per machine

[Documentation](README.md) / [Project](../README.md)

`pulsarfs instance` runs on every machine of a cluster, for example on each
manager and worker of a Swarm. Three machines get a role: two store the files and one
is the witness. The other machines forward the requests of their
clients. Some of them can be in reserve.

The instances choose the first three machines together and store the result. After that,
[the usual votes](high-availability.md) decide which copy is the primary. Docker managers,
their number and their leader have no influence on the roles.

With `recovery=automatic` in the list, the roles
[move to a reserve](pool.md) after a loss or on request. Otherwise the initial charter stays in place. An
operator can then [prepare a reserve](#prepare-a-reserve) and authorize its disk for either copy after a loss.

Version 1.0.5 created identities without a key. This version refuses them, and there is no conversion:
create new instance directories.

## List the machines

Use the same list on all machines. Each line has a unique host name and options.

```text
# hosts
m1  roles=data,witness  domain=rack-1  dir=/srv/pulsarfs  free=20G
m2  roles=data,witness  domain=rack-2  dir=/srv/pulsarfs  free=20G
m3  roles=witness       domain=rack-3
w1  roles=data          domain=rack-4  dir=/srv/pulsarfs  free=20G
w2
```

| Option | Meaning |
| --- | --- |
| `roles` | What the machine may do: `data`, `witness` or both. Without it, the machine only serves clients. |
| `domain` | Machines with the same value can fail together, for example because of a shared switch. By default, each machine has its own domain. |
| `dir` | The only directory that may hold a role on this machine. Use the path that the instance sees. |
| `free` | Free space necessary before the machine can get a copy. |
| `id` | The authorized identity of the machine, as `pulsarfs enroll` prints it. By default, each machine keeps the first one that it finds on its route to the host. |
| `former` | Identities of lost directories of this machine, separated by commas. They only prove its vote on the first roles and give no access. |
| `added` | `added=yes` marks a host with `roles` that you add after the first roles were chosen. It has no vote on them. |

The three roles go to different machines and different domains. The first hosts in the
list have priority. For the witness, a host that may not store data has priority.
Two instances on the same running kernel count as one machine, also in containers.

**Before the first start, give all machines the same list.** A majority of the hosts with
`roles` must agree on the first roles. After that, you can add hosts at any time. Mark new ones that have `roles` with `added=yes`:
without it, they count as voters that did not agree, and new instances can refuse the roles. With [automatic
recovery](pool.md), `former` and `added` are not necessary. The instances
read the file again when it changes, so replace it with an atomic rename. Removing a
host that has a role does not stop it, but `pulsarfs cluster` shows a warning.

## Start an instance

```text
pulsarfs instance DIR CLUSTER HOST HOST_LIST ROUTES_DIR [GATE_SOCKET]
```

To install it as a service together with the SSH connections, use [the script for a Swarm](deployment.md).

`DIR` is private and permanent. It holds the secret key of the machine and, if it has
a role, its copy or its votes. **Never copy it to another machine and never delete it to
solve a problem.** `ROUTES_DIR` contains one socket for each other machine:
`m2.sock` leads to `cluster.sock` in the `DIR` of `m2`. Use authenticated
SSH forwards, [as between two computers](two-hosts.md#test-on-two-computers).
Each machine needs a route to all the others. Each route must really lead to the
named machine, because the first identity comes from there. To exclude this
risk, run `pulsarfs enroll DIR CLUSTER HOST` on each machine first and put the printed identities into the list.
A machine that cannot reach all the others also needs these identities, and so do the others for this machine.

`GATE_SOCKET` is a second path for `cluster.sock` with mode `0660`. Put it into a directory that only the instance and the account
for incoming SSH connections can enter. This account then needs no access to `DIR`.

With [automatic recovery](pool.md), each instance also writes the file `pool` for `mount --pool`,
and keeps the data of its roles in `member`.

Each instance creates these sockets in `DIR`. Their paths stay valid
when another copy becomes primary.

| Socket | Use |
| --- | --- |
| `cluster.sock` | Status of the cluster, and the only socket that other machines need |
| `a.sock`, `b.sock` | API of copy A and copy B, on whichever machine they are |
| `submit.sock` | File commands such as `create` and `append`, sent to the primary if it is known |
| `peer.sock`, `a-peer.sock`, `b-peer.sock`, `witness.sock` | Internal |

To mount the files on any machine, or to start the Docker driver, use the two API sockets:

```sh
pulsarfs mount --ha prod /srv/pulsarfs/a.sock /srv/pulsarfs/b.sock /mnt/files
```

## Try it on one machine

[Build the executable and set PATH](getting-started.md#build-the-binary). `PULSARFS_MACHINE`
simulates different machines. Never set it on real ones.

```sh
lab=$(mktemp -d)
mkdir "$lab/routes"
printf '%s\n' 'm1 roles=data,witness' 'm2 roles=data,witness' \
    'm3 roles=data,witness' 'w1' > "$lab/hosts"
for host in m1 m2 m3 w1; do
    ln -s "$lab/$host/cluster.sock" "$lab/routes/$host.sock"
    PULSARFS_MACHINE=$host pulsarfs instance "$lab/$host" test "$host" \
        "$lab/hosts" "$lab/routes" &
done
until pulsarfs cluster "$lab/w1/cluster.sock" | grep "state=ready"; do sleep 1; done
pulsarfs cluster "$lab/w1/cluster.sock"
pulsarfs create "$lab/w1/submit.sock" notes
pulsarfs append "$lab/m1/submit.sock" notes first
pulsarfs append "$lab/m2/submit.sock" notes second
pulsarfs cat "$lab/w1/submit.sock" notes
```

The last command prints `firstsecond`. To stop the lab, run `kill` with the process
IDs from `jobs -p`. The service of a role stops together with its instance.

## Monitor the cluster

`pulsarfs cluster SOCKET` works on every machine, also without a primary. It prints one line
for the cluster and one for each host, with `key=value` fields. Texts are in quotes.
Each instance shows what it can reach itself, so query more than one.

```text
cluster=test state=ready generation=1 term=4294967297 primary=m1 copies=2 a=m1 b=m2 witness=m3 reason=""
host=m1 online=true role=a service=primary copy=current seq=3 domain=m1 data=yes witness=yes free=…
host=w1 online=true role=client service=- copy=none seq=- domain=w1 data=no witness=no free=…
```

| `state` | Meaning |
| --- | --- |
| `waiting` | No roles yet. `reason` lists each storage host with the cause. |
| `ready` | Both copies store each change, and all three roles run. |
| `degraded` | Changes are possible, but a role is missing. With `copies=1`, they are [on one disk only](ha-recovery.md#continue-with-one-copy). |
| `read-only` | Confirmed files are readable. Changes wait for the other copy. |
| `unavailable` | This machine reaches no primary that serves files. |

| Field of a host | Values |
| --- | --- |
| `role` | `a`, `b`, `witness`, `reserve` (authorized, but without a role), `evacuated`, `client` or `unlisted` |
| `service` | What runs now: `primary`, `replica`, `candidate`, `witness`, `starting` or `-` |
| `copy` | `current`, `behind`, `new`, `rebuilding`, `damaged`, `unused` (without a role), `none` or `unknown` |
| `data`, `witness` | `yes`, `no` (not authorized) or `blocked` (authorized, but see `reason`) |
| `free`, `dir`, `disk` | Free bytes, directory, and [identifier of the disk](ha-recovery.md#replace-a-lost-disk) that holds the copy |
| `id`, `machine`, `domain` | Identity of the directory (for an offline machine with a role, the identity that got it), running kernel and failure domain |

Administrative commands such as `pulsarfs degraded` need the primary: use `a.sock` if
`primary` is the host after `a=`, or `b.sock`. Run them on a machine that holds copy A or B.
[Other machines may not](#what-each-machine-may-do).

## What each machine may do

The identity is the fingerprint of an Ed25519 key in `DIR`. Instances sign
all their calls and answers, except for the output of `pulsarfs cluster`. A signature is valid for one
connection to one machine. A name in the list is not sufficient without its key.

| Machine | Access through other instances |
| --- | --- |
| Not in the list, or with another identity | Status only |
| Reserve for data | The same as a client, and the [preparation of its own copy](#prepare-a-reserve): registration of one disk, its state and confirmed contents. It cannot vote, replicate, remove a registration or reach the one of another host. |
| Client, reserve or witness | All files, sessions and status. `degraded`, `replace`, `compact`, `fence` and the preparation of a replacement fail. |
| Holder of copy A or B | Also administration, votes of the witness, and replication with the other copy |

With [automatic recovery](pool.md), every host listed with `data` has the rights of a holder, because it can become
one at any time. All others have the rights of a client. A new machine also accepts the
first roles if a majority of the storage hosts reports them, since the first holders may be gone.

This limits the damage of a compromised client, but it still controls all files. The
holders of the roles must be trustworthy: the votes protect against failures, not against a
holder that lies. SSH must protect the connections, because only the calls that open them are signed.
Give other machines access to `cluster.sock` only. The sockets of the services in `data` and
`witness` do not check identities.

With automatic recovery, the first line contains `recovery=automatic` and `generation=0`, and a reserve
has `service=reserve`. After a loss, it can take up to eight seconds until the lost host is shown as offline.

## How the first roles are chosen

1. Each instance creates a random identity and asks the others for theirs.
2. Three suitable hosts must be online. The instances wait up to a few seconds for the
   other hosts of the list. If three hosts are missing, nothing is created.
3. One host proposes the roles. Each storage host stores its vote on disk before it answers.
   The choice needs the three future holders and a majority of all storage hosts.
   Each vote is signed.
4. The other instances accept the result only with valid signatures of the three holders and of
   a majority of the storage hosts in their own list, not only of those that the result names.
   A report without them changes nothing, and `reason` names its sender.
   The signature of a replaced holder counts only if the list contains its identity as `former`.
5. Each holder creates its directory with the identities of all three. A
   voter refuses messages from any other group.

Two majorities always share a host. So the choice is unique if instances start
at the same time, restart or lose their connection. If a proposed host stops during step 3, start
it again: the others cannot know whether the choice was already complete. An instance whose directory was deleted
during this step gets no vote from the hosts that know its former identity.

A host starts a role only if its name and identity match. If somebody moves a directory so that two
roles are on one machine, only the first role in the order A, B, witness runs.

## Prepare a reserve

This section and the next one apply without `recovery=automatic`. With it, use
[`preload`](pool.md#start-a-cluster), and let the primary replace lost machines.

On a running instance with `role=reserve data=yes` in a different
failure domain and on a different machine from all three active roles,
use its existing routes while all three are online. Save the disk ID.

```sh
disk=$(pulsarfs standby prepare /srv/pulsarfs 16M)
pulsarfs standby check /srv/pulsarfs/standby
pulsarfs cluster /srv/pulsarfs/cluster.sock
```

Each reserve can register one disk. To prepare another one, first run `pulsarfs standby remove`
for the old disk on the machine of the witness, [as for any standby](ha-recovery.md#monitor-or-retire-a-standby).
Do the same once for reserves that an earlier version registered through an instance,
then prepare them again.

Omit the rate for an empty standby. The service runs separately from
the instance. Repeat preparation after restart or supervise
[`standby run`](ha-recovery.md#keep-a-standby-for-either-copy).
The reserve's line shows `standby=online` or `standby=offline`.
When online, `standby_disk`, `standby_seq`, `standby_reason` and the
[preparation fields](ha-recovery.md#monitor-or-retire-a-standby) describe
the extra disk. Its state has no effect on cluster readiness.

For manual replacement below, first fence the lost host. Stop the
standby with `pulsarfs standby stop /srv/pulsarfs/standby` and stop
its instance. Keep the reserve's original directory. Enroll the failed
slot in a fresh directory on this machine on the same filesystem.
In place of `pulsarfs prepare`, rename only the stopped `standby`
subdirectory to `data` inside the new instance directory. Put the new
identity and the `former` one into the host list, as below. Use the saved
disk ID for `new_disk`. Update the private routes and host list paths
for this instance. Its supervisor starts the reserve and waits for
authorization. Never transfer an instance identity or an active ballot.

## Replace a lost machine

For a fresh, authorized SSH host, use [one-command replacement](replace-host.md).
This changes the storage disk and routes without changing the original charter.

For the manual procedure below, the machine keeps its name and its role. This applies to a machine with a copy. The other copy and
the witness must be online. The example replaces copy `a` on `m1`.

1. Make sure that the old machine or disk can never start again.
2. Create a directory with a new identity, then an empty copy. The first command prints the
   identity, the second one the disk:

   ```sh
   pulsarfs enroll /srv/pulsarfs prod m1
   pulsarfs prepare /srv/pulsarfs/data prod a
   ```

3. Add `id=` with the new identity and `former=` with the lost one to the line of `m1` in the host list,
   on all machines. While `m1` is offline, `pulsarfs cluster` on another machine shows the lost identity as `id`.
   It can then no longer use the name or the role. Start the instance.
4. Authorize the disk on the machine with the primary, here copy `b`:

   ```sh
   pulsarfs replace /srv/pulsarfs/b.sock a "$new_disk"
   ```

5. Wait for `state=ready`.

If only the directory `data` is lost, skip `enroll` and step 3. Never replace the directory `witness` with an
empty one: it could help to elect an outdated copy. Both copies continue without the
witness in strict mode. This version cannot give the role of a lost witness to another machine.
