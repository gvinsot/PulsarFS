# Automatic promotion

[Documentation](README.md) / [Project](../README.md)

With the `primary` and `replica` commands, you assign the roles.
With `pulsarfs node`, either copy can become primary. If the primary stops,
the other copy takes over and serves all confirmed data after about five seconds.
A slow disk adds the time to synchronize a few small files.
A third service, the witness, has a vote but stores no files.
Here, each role stays on its host. To move roles to reserve hosts
automatically, use [automatic recovery](pool.md).

| Service | Command |
| --- | --- |
| Copy A | `pulsarfs node DIR PAIR a PEER_SOCKET WITNESS_SOCKET` |
| Copy B | `pulsarfs node DIR PAIR b PEER_SOCKET WITNESS_SOCKET` |
| Witness | `pulsarfs witness DIR PAIR` |

A and B are data slots and C is the witness slot. Each has one vote.
**Place C in a third failure domain.** For example, use the third existing
Swarm manager if A and B run on the other two hosts and C has independent
power, storage and network paths. Check the underlying hypervisors and
switches too. Give C a private persistent directory outside PulsarFS.
Keep its state across container replacements. Never schedule a second
instance of a slot against an empty directory. To replace a lost disk of A or B,
[authorize the new one](ha-recovery.md#replace-a-lost-disk).

The [Docker manager quorum](https://docs.docker.com/engine/swarm/admin_guide/#maintain-the-quorum)
controls Swarm management. With three managers, it takes two to change
Swarm state. PulsarFS counts only A, B and C for this pair. It never uses
Docker leadership, manager availability or scheduling as a grant or fence.
A running pair can keep writing during a Docker election. A healthy Docker
quorum cannot authorize a write to an isolated copy.

To start these services automatically on three machines of a larger cluster and reach
them from all others, use [one instance per machine](cluster.md).

## Start a local pair and witness

In a fresh shell, [build the executable and set PATH](getting-started.md#build-the-binary).
Use a separate directory for this lab. This exercises the
protocol but provides no protection against host failure.

```sh
lab=$(mktemp -d)
pulsarfs witness "$lab/c" test &
witness=$!
pulsarfs node "$lab/a" test a "$lab/b/peer.sock" "$lab/c/witness.sock" &
node_a=$!
pulsarfs node "$lab/b" test b "$lab/a/peer.sock" "$lab/c/witness.sock" &
node_b=$!
sleep 5
pulsarfs status "$lab/a/api.sock"
pulsarfs status "$lab/b/api.sock"
```

Wait for one `role=primary` with `access=write` and `copies=2`. Either A or B
can win. If the pair stays read-only, check [quorum and recovery](ha-recovery.md).

On different computers, forward `peer.sock` of each copy to the other one and
`witness.sock` to both, [as with fixed roles](two-hosts.md#test-on-two-computers).
Keep these sockets private.

## Submit changes through either copy

Each node exposes `submit.sock` for direct file operations. In the lab,
try these commands with both copies online.

```sh
pulsarfs create "$lab/a/submit.sock" notes
pulsarfs append "$lab/b/submit.sock" notes first
pulsarfs append "$lab/a/submit.sock" notes second
pulsarfs cat "$lab/b/submit.sock" notes
```

The last command prints `firstsecond`. The replica relays a request once over the peer tunnel with the pair,
membership and current term. The primary orders local and relayed operations
in one queue. Only the primary validates a change. Loss of the return path
can leave the outcome unknown. The relay never retries a write. Use
`api.sock` for local diagnosis and HA discovery. Direct file operations
on that socket still require the local node to be primary. Status always
describes the local node.

## Follow the primary from a mount or Docker

On **every eligible client host**, provide independent private routes to the
two `api.sock` sockets. A route can be local or an authenticated SSH stream
forward. Keep each local socket path stable across tunnel restarts. A third
Swarm node needs both forwards and no local copy. Use the same unique pair
name everywhere, with the socket for A first and B second. For example, with
the lab above, choose one of these commands per mount point.

```sh
mkdir "$lab/mnt"
pulsarfs mount --ha test "$lab/a/api.sock" "$lab/b/api.sock" "$lab/mnt" &
```

For [host replacement](replace-host.md#keep-client-paths-stable), provision
the two fallback forwards through C alongside the direct routes.

For [Docker Swarm](docker-swarm.md), start the driver on each eligible
node using its two private forwarding paths.

```sh
sudo mkdir -p /srv/pulsarfs /run/docker/plugins
sudo pulsarfs docker --ha test /run/pulsarfs/a.sock /run/pulsarfs/b.sock /srv/pulsarfs
```

With `--ha`, the client checks the pair, copy, elected primary, term and
access on the connection that carries each operation. The node rechecks the
mandate before execution. The client remembers the highest term it has seen
and rejects conflicting primaries and regressions in confirmed data. Protect
the socket directories and authenticate both tunnels. The single-socket
forms still use a fixed endpoint. Use `pulsarfs status` on each API socket for diagnosis.

Existing mounts keep their paths and open inodes. A new mount requires a
readable confirmed root. It can start with one copy. While `access=read`,
write opens, changes and `fsync` return `EROFS`. They resume automatically
when the primary permits writes, including [with the witness](ha-recovery.md#continue-with-one-copy).
An unavailable or reclaimed open inode causes an error such as `ESTALE`.
Reopen the intended file after checking its identity.

Each HA RPC has a nine-second budget, including discovery and retries.
A probe has up to 750 ms. Reads can retry automatically. If discovery
cannot find a usable primary, the client returns `EHOSTUNREACH`.
**A lost reply to a change means the result is unknown.** The client
returns `EIO` and never automatically repeats an uncertain create, append
or rename. Wait for recovery and check the confirmed contents before
issuing a new operation. An application retry is a separate request.

## What each copy can do

`status` works on both copies at any time.

| `access` | Meaning |
| --- | --- |
| `write` | Changes are possible. With `copies=2`, each change is stored on both copies before the answer. With `copies=1`, the [degraded mode](ha-recovery.md#continue-with-one-copy) is active. |
| `read` | Reads show the confirmed data. HA mounts refuse changes with `EROFS`. Direct changes can return `EIO`. |
| `none` | This copy is not the primary, or it cannot prove which data is confirmed. `reason` explains why. |

## Stop the local pair

Stop clients first. If you mounted the tree, unmount it with
`fusermount3 -u "$lab/mnt"`. In the shell that started the three services, run

```sh
kill "$node_a" "$node_b" "$witness"
```

Keep all three directories together for a restart. Read the
[recovery procedures](ha-recovery.md#after-a-failure) before changing any voter.
