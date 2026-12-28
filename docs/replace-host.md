# Replace a lost storage host

[Documentation](README.md) / [Recover an elected pair](ha-recovery.md)

Run this on the surviving **data host** as the account running its elected
node. Here B has failed, D is the authorized SSH name of a new machine and
C is the witness. To replace A, use `A` in the same command on B.

**Replacement revokes the old disk permanently.** Preserve any surviving
directory for diagnosis. A write acknowledged on just the lost disk in
[degraded mode](ha-recovery.md#continue-with-one-copy) cannot be recovered
from C. An outdated survivor cannot obtain a mandate to replace it.

```sh
pulsarfs node replace B D --dry-run
pulsarfs node replace B D
```

The first command is optional. It checks placement, the live witness and the
space estimate without creating anything. The second waits for election,
installs D, changes the peer route and follows the rebuild to
`copies=2 synchronous lag=0`. It never logs in to B. Keep using the same
mounts, Docker driver and stacks.

## Authorize a destination

D needs no PulsarFS installation, prior checkpoint, Docker driver or FUSE
mount. Use a Linux host with the same architecture and runtime libraries as
the survivor. Provide a dedicated account with a writable home, a persistent
systemd user manager (lingering enabled), a POSIX shell, GNU coreutils,
awk, cmp and util-linux. Use a private, persistent local filesystem that
supports execution, directory sync, locks, hard links and Unix sockets.
Reserve an absent directory under a writable trusted parent, or an empty
0700 directory owned by the account. No disk is formatted. The command
refuses a foreign directory and never adopts an existing active node.

On the data hosts and C use the same release, with `pulsarfs` on PATH,
the same OS utilities and persistent user managers. Give the service accounts
noninteractive [OpenSSH](https://man.openbsd.org/ssh) access from each
potential survivor to C and D, and independently from C to D. Use the same
SSH aliases, pin each host key in advance and use dedicated keys available
after a restart. D must permit Unix socket forwarding both ways and
[`StreamLocalBindUnlink yes`](https://man.openbsd.org/sshd_config#StreamLocalBindUnlink)
for the dedicated account to reconnect after a tunnel outage. Keep these
private paths exclusively for PulsarFS. Access grants control of the pair.

Put the authorized destinations on the survivor in `/etc/pulsarfs/replace.json`
or supply `--config FILE`. Restrict edits to trusted administrators.
Use the local node directory for `source` and the remote witness directory
for `witness.dir`. Obtain D's lower-case machine ID and filesystem UUID from
trusted inventory (`/etc/machine-id` and `findmnt -rn -o UUID -T /srv` for a
directory on /srv). For example, with distinct local disks on three hosts,

```json
{
  "source": "/srv/pfs/a",
  "witness": {"host": "C", "dir": "/srv/pfs/c"},
  "targets": [
    {
      "host": "D",
      "dir": "/srv/recovery",
      "machine": "dccb08741ab64d7ea9ba2325b7c369db",
      "uuid": "cc16990c-8d0b-46c2-9aa4-aeb7370c6608"
    }
  ]
}
```

Use short absolute paths without symlinks (60 bytes maximum), simple SSH
aliases and one entry per alias. Names use ASCII letters, digits, dot,
underscore and hyphen. The command checks three distinct machine IDs and
filesystem UUIDs. Check hypervisors, physical storage and power domains
separately. Different UUIDs cannot establish physical isolation on shared
storage. Keep the disk mounted across reboots.

## Keep client paths stable

With [one instance per machine](cluster.md), set `source` to the surviving
instance's `data` directory and `witness.dir` to the witness instance's
`witness` directory. Updated instances provide the fallback routes
automatically over their existing cluster connections. D runs a standalone
elected copy under systemd. The cluster charter continues to show the
initial host names. Check the actual copies with `status` on the survivor
and the replacement route. Use an authorized fresh host outside the
existing instance directories.

For standalone nodes, at **initial deployment** retain the two direct
[HA routes](high-availability.md#follow-the-primary-from-a-mount-or-docker)
and provide two fallback forwards to C alongside them. For example, if
the driver uses `/run/pfs/a.sock` and `/run/pfs/b.sock`, supervise this
connection on each client in a private directory. C can use local links.

```sh
ssh -NT -o ExitOnForwardFailure=yes -o StreamLocalBindUnlink=yes \
  -L /run/pfs/a.sock.via-c:/srv/pfs/c/.ha/a.api \
  -L /run/pfs/b.sock.via-c:/srv/pfs/c/.ha/b.api C
```

The remote endpoints can be absent until the first replacement. After the
rebuild C forwards the affected slot to D. Clients probe these extra paths
if neither direct route serves, checking the same pair, slot, term and
confirmed sequence. No client file or socket changes during replacement.
Clients with only the original two forwards can keep using the survivor,
but cannot reach D if the survivor later fails. Install the fallback routes
when upgrading such deployments. C stores no volume data.

## Follow an operation

The plan lists the elected source, term, volume names, destination and
filesystem. Space estimates in bytes include the checkpoint, journal,
working files, executable and a reserve. Allow additional room for live
writes. The transfer displays bytes, lag in journal changes, a time estimate
for the current transfer once a rate is available, and both nodes' errors.

The survivor and C each maintain an independent SSH tunnel to D. The command
checks the executable checksum, the actual endpoints on both reverse paths
and the identity of the prepared disk before requesting authorization.
The survivor records a pending exclusion before asking C. After C stores
the new identity, the survivor switches its peer route. D remains a
nonvoter through [copy, verification and catch-up](ha-recovery.md#replace-a-lost-disk).
Strict mode keeps confirmed reads available. Degraded writes still require
the witness and the configured allowance. A recovered B cannot vote or
receive new changes, even after restart.

If interrupted, fix connectivity or increase space and **repeat the same
command**. The user units restart automatically. Check them with
`systemctl --user status 'pulsarfs-*'` on each host. Preserve D's entire
directory and the private `.ha` directories alongside the ballots. They
hold the disk identity, routes and outstanding operation. A retry reuses
the disk and any verified progress. The CLI can exit before the background
transfer finishes. Repeat it to verify both copies and publish the client
route. An automated selector should invoke this same command on the
survivor. Concurrent invocations follow the running operation and cannot
admit a second destination for that loss.

Upgrade all voters together using the [offline upgrade procedure](storage.md#upgrade-an-existing-volume).
The new management messages extend PF13. Older nodes cannot process a
replacement plan or answer a route probe. There is no journal conversion.
Use [manual disk preparation](ha-recovery.md#replace-a-lost-disk) for a
standalone checkpoint or independently managed tunnels.
