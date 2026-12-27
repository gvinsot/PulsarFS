# PulsarFS

PulsarFS is a prototype file system for Linux. It uses Rust and the
low-level [FUSE interface](https://docs.rs/fuser/0.23.0/fuser/trait.Filesystem.html).
**Two computers can read and change files in the same directory tree.**
Each computer keeps a journal of file data and metadata on its local disk.
[Docker Swarm services](#docker-swarm-volumes) can use named volumes in this tree.

> **Experimental version.** Use only test data.
> If the replica stops, you can [read confirmed data](#if-the-computers-cannot-communicate) but not change files.
> If the primary stops, no computer can read or write files, unless
> [votes decide the roles](#automatic-promotion). Changes on one copy require
> [your permission](#continue-with-one-copy), because they can be lost.
> Each volume has [its own limits](#volume-limits), by default 64 MiB of logical
> data and 4,096 inodes. The inode limit includes the volume's directory.

## One directory tree on two computers

Applications can write to files on each FUSE mount (*write/write*).
In the fixed-role example below, the primary service on computer A controls
the sequence of all operations. With [automatic promotion](#automatic-promotion),
either copy can hold that role and both can receive requests.
Computer B runs the replica service.
A also processes all read requests.

```text
Computer A                                 Computer B
FUSE mount A                               FUSE mount B
      │                                          │
      ▼                                          │
Primary A ◄──────────── requests ────────────────┘
      │
      ├── journal A ──── operations ────► replica B ── journal B
      └────────────── acknowledgment ◄─────────┘
```

For example, two processes try to create the same file at the same time.
They use [`O_CREAT | O_EXCL`](https://man7.org/linux/man-pages/man2/open.2.html).
If the file name is available, only one process creates the file.
The other process gets the error `EEXIST`.

When A processes an `O_APPEND` request, it writes the data at the end of the file.

You can create, list, rename, and delete files and directories.
You can read, write, truncate, and synchronize files.
You can also change file owners and [permissions](#owners-and-permissions).
PulsarFS supports [hard links](#hard-links), [symbolic links](#symbolic-links)
and [sparse files](#sparse-files) on both mounts.

FUSE uses direct I/O for file data.
The cache lifetime for attributes is zero.

## Local test

Use Linux, Cargo, a C compiler, and a stable version of Rust (1.89 or higher).
You can run the Cargo tests and the command-line client without FUSE.
To mount the file system, you must have `/dev/fuse`.
If you are not the root user, `fusermount3` is also necessary.

### Start the services

Build PulsarFS in the project directory.
In the same shell, start the replica first.
Then start the primary.

```sh
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
lab=$(mktemp -d)
mkdir "$lab/mount-a" "$lab/mount-b"
pulsarfs replica "$lab/b" test &
replica=$!
pulsarfs primary "$lab/a" test "$lab/b/replica.sock" &
primary=$!
```

Wait for the startup message from each service.
Each service creates a private directory for its volume.
To open the volumes again, use the same paths, pair identifier, and roles.

### Test the command-line client

These commands create a file, write `Hello` to it, and read it again.
The last two commands synchronize the volumes and show the command-line help.

```sh
api="$lab/a/api.sock"
pulsarfs create "$api" /note
pulsarfs write "$api" /note 0 Hello
pulsarfs cat "$api" /note
printf '\n'
pulsarfs sync "$api"
pulsarfs --help
```

### Volume limits

A *volume* is a directory with its own limits for bytes and inodes. When one
volume is full, the others still accept data if the disks have free space.
The root directory is also a volume. It contains everything that is not in
another volume.

```sh
pulsarfs volume "$api" /media 10G 100000
pulsarfs quota "$api" /media
# bytes=0 inodes=1 max_bytes=10737418240 max_inodes=100000
pulsarfs limit "$api" /media 20G 200000
pulsarfs limit "$api" / 1G 10000      # The root volume
```

Without the two numbers, `volume` uses 64 MiB and 4,096 inodes. A size is in
bytes or ends in `K`, `M`, `G` or `T` (powers of 1,024). The maximum is 1 TiB
and 1,048,576 inodes for each volume, with up to 4,096 volumes. You can
change the limits at any time, but not to less than the current use.
You cannot turn an existing ordinary directory into a volume.

On a mount, `df` in a volume shows the limits and free space of that volume.
A limit does not reserve disk space. `df` does not show the free space of
the disks on A and B, so monitor them separately.

Files cannot move or have hard links between two volumes. As between two
file systems, `rename` and `link` return `EXDEV`, and `mv` copies the file.
A write that would make one file larger than the entire volume returns
`EFBIG`. Other changes beyond a limit return `ENOSPC`.

### Owners and permissions

Each file, directory and symbolic link has a numeric user ID (UID), group ID
(GID) and mode. Both computers store the same values. On each mount, Linux
uses them to check every access, with the usual rules for owner, group and others.
A changed mode applies to the next access on both mounts. Files that are already
open stay open, as on a local file system.

- A new file belongs to the process that creates it. In a directory with the
  set-group-ID bit, it gets the group of the directory.
- `chown`, `chmod`, and the sticky bit work as usual. PulsarFS mounts ignore the
  set-user-ID and set-group-ID bits of programs (`nosuid`).
- PulsarFS compares only numbers. Use the same UID and GID for an account
  on all computers.

If root starts `pulsarfs mount`, all users can use the mount within these
permissions. The root directory starts with mode `0700`, so grant access first.
Mounts of other users only accept their own user. To change this, enable
`user_allow_other` in `/etc/fuse.conf` and add `--allow-other`.

You can also use the command-line client. Its new files belong to the user
who runs the command.

```sh
pulsarfs volume "$api" /team
pulsarfs chown "$api" /team 1000:1000
pulsarfs chmod "$api" /team 750
pulsarfs stat "$api" /team owner    # 1000:1000
pulsarfs stat "$api" /team mode     # 750
```

The permissions apply to mounts only. **A user or computer with access to the
API socket can read and change everything**, so keep the socket private.
The root directory of the tree and inodes from earlier versions have no owner
at first. `stat` shows `none`, and each mount shows the user who started it.
The first `chown` or `chmod` on a mount, or `pulsarfs chown`, records an owner.

### Hard links

A [hard link](https://man7.org/linux/man-pages/man2/link.2.html) gives an
existing file another name. Both names refer to the same inode. A change to
the data or permissions through one name is visible through the other.

Use the file from the previous example to try this feature.

```sh
pulsarfs mkdir "$api" /docs
pulsarfs ln "$api" /note /docs/alias
pulsarfs stat "$api" /note ino
pulsarfs stat "$api" /docs/alias ino    # Same inode number
pulsarfs stat "$api" /note links        # 2
pulsarfs rm "$api" /docs/alias
pulsarfs stat "$api" /note links        # 1
pulsarfs rmdir "$api" /docs
```

On Linux, use `ln` with both paths on the same mount. The new name appears
on both mounts. The destination must be a new name. You cannot create a
hard link to a directory.

A volume can hold additional file names for up to half of its inode limit,
and at least 2,048.
Each file counts only once toward the inode and data limits. Removing one
of several names frees a name slot. After you remove the last name, open
file descriptors still work. The inode counts against the quota until the
last descriptor on either mount [is closed](#reclaim-deleted-files).

### Symbolic links

A [symbolic link](https://man7.org/linux/man-pages/man7/symlink.7.html)
stores a path. Both computers store the same path, even if the target
does not exist. A relative path starts in the directory that contains the
link. For example, use the `/note` file from the local test.

```sh
pulsarfs mkdir "$api" /links
pulsarfs symlink "$api" ../note /links/current
pulsarfs readlink "$api" /links/current    # ../note
pulsarfs cat "$api" /links/current         # Hello
pulsarfs rm "$api" /links/current          # Keeps /note
pulsarfs rmdir "$api" /links
```

Use `ln -s` and `readlink` on a mount. **Use relative paths within the
shared tree if the mount points differ.** On a mount, Linux resolves an
absolute path from the root of the calling process. A link can lead outside
the mount. Only follow links from writers you trust.

The command-line client resolves paths inside the volume. An absolute
target starts at the volume root. A path can follow up to 40 links.
`stat`, `readlink`, `ln`, `mv` and `rm` act on the final link itself.
File operations such as `cat` and `write` follow the link to its target.
Each symbolic link uses one inode. Its target counts toward the logical
data limit and must contain 1 to 4,095 bytes without a NUL byte.

### Sparse files

PulsarFS allocates disk space in 4 KiB blocks when you write data.
If you extend a file with `truncate`, the new full blocks stay empty.
These empty areas are called holes. A read from a hole returns zeros.
The volume limit applies to the logical file sizes, including holes.

This example creates a 12 KiB file and writes to its middle block.
The offsets and lengths are in bytes. The `blocks` value counts allocated
space in units of 512 bytes, as in Linux `stat`.

```sh
pulsarfs create "$api" /sparse
pulsarfs truncate "$api" /sparse 12288
pulsarfs write "$api" /sparse 4096 Hello
pulsarfs stat "$api" /sparse            # size=12288 blocks=8
pulsarfs seek "$api" /sparse 0 data     # 4096
pulsarfs seek "$api" /sparse 4096 hole  # 8192
pulsarfs punch "$api" /sparse 4096 4096
pulsarfs stat "$api" /sparse            # size=12288 blocks=0
```

On a mount, use [`SEEK_DATA` and `SEEK_HOLE`](https://man7.org/linux/man-pages/man2/lseek.2.html)
to locate data and holes. A block that contains only written zeros still
counts as data. The end of the file is the last hole.

Use [`fallocate --punch-hole`](https://man7.org/linux/man-pages/man2/fallocate.2.html)
to clear a range on a mount. This is the only supported `fallocate` mode.
Like `pulsarfs punch`, it releases whole blocks and sets the specified bytes
in partial blocks to zero. The file size stays the same. Both services record
the change in their journals. Earlier records still contain the original data.
You can [compact the journals](#compact-the-journals) to remove old records.

### Test the FUSE mounts

To test the usual Linux system calls, mount the same directory tree twice.

```sh
pulsarfs mount "$api" "$lab/mount-a" &
pulsarfs mount "$api" "$lab/mount-b" &
```

Wait until the two mounts are active.
Append text to the file on mount B.
Read the file on mount A.

```sh
mountpoint "$lab/mount-a" && mountpoint "$lab/mount-b" &&
    printf ' everyone\n' >> "$lab/mount-b/note" &&
    cat "$lab/mount-a/note"
```

The `cat` command shows `Hello everyone`.

### Advisory file locks

Both mounts coordinate locks by inode, including through hard links and
renames. Programs must cooperate by taking locks before accessing the data.
As on Linux, the two lock families are independent.

- `flock` covers the whole file. Duplicated or inherited descriptors share
  the lock until the last copy closes.
- POSIX `fcntl` locks apply to byte ranges. A length of zero extends to the
  end of the file, including future growth. Closing any descriptor for the
  file on that mount releases the process's locks. `F_GETLK` reports a
  conflicting range and the holder's PID on its own host.

Shared locks can overlap. An exclusive lock conflicts with any other
owner's lock on the same bytes in the same family. Nonblocking calls return
`EAGAIN` (`EWOULDBLOCK` for `flock`). Blocking calls retry until granted,
interrupted or a service error occurs. There is no deadlock detection or
guaranteed queue order. Each volume supports 16,384 lock ranges and 16,384
lock sessions.

The primary records grants and releases on both computers. Compaction
and restarts preserve them. During an outage, lock calls can return `EIO`.
After an uncertain result, stop using the protected data and close the
descriptor. The mount retries failed close notifications. A network timeout
or an expired open-file lease cannot transfer a lock to another owner.

The first lock request on a mount starts a local `watch-locks` helper.
It detects mount exit through a pipe and retries cleanup after a disconnect.
If the entire host or the helper is lost, the primary keeps the locks until
you [exclude the lost client](#exclude-a-lost-client).

With [elected roles](#automatic-promotion), a new primary knows all locks. A
mount continues in the same session and keeps its locks. While `access=read`,
no client can take a lock.

### Exclude a lost client

A mount has a *session* from its first lock request on. A Docker driver has one
from its start. Each request of the mount then contains the session ID. When you
exclude a session, both copies first record this. From then on, every
primary refuses all requests of the old mount, also reads, with `ESTALE`. The
same record frees its locks, so another client can only get them after that.

```sh
pulsarfs sessions "$api"
# session=4f1c… node=none host="" locks=1 mounts=0 last_seen=312s verified=-
# session=90ab… node=77d2… host="machine-b" locks=0 mounts=2 last_seen=4s verified=yes
pulsarfs fence "$api" 4f1c…    # The complete ID of the session or node
```

Use the API socket of the primary. The other clients and services continue.

- **PulsarFS never excludes a client because of a timeout.** `last_seen` is the
  time since its last request. A connected mount sends one every 10 seconds. After
  a restart or promotion, it is `unknown` until the first request.
- A mount also writes its session ID to its standard error output.
- If the client returns, its applications get `ESTALE`. Stop them, unmount the
  file system, and mount it again.
- PulsarFS can only refuse access to its own files. If the applications also
  change other systems, first make sure that the old host has stopped.
- If `fence` returns `EIO`, the result is uncertain. Repeat it until it succeeds
  or reports that the session does not exist.

### Stop the local test

If you used FUSE, unmount the file system at each mount point.

```sh
fusermount3 -u "$lab/mount-a"
fusermount3 -u "$lab/mount-b"
```

Stop the two services. The volumes stay in `$lab`.

```sh
kill "$primary" "$replica"
```

## Test on two computers

Use the same executable file on the two computers.
In this example, user `alice` has an account on each computer and SSH access
from A to B. The account must have the same UID and GID on both computers
(`id alice`), because PulsarFS [compares only numbers](#owners-and-permissions).
Change the absolute paths as necessary.

On **each computer**, create the two directories.
The first is a private directory for PulsarFS. The second is an empty mount point.

```sh
mkdir -m 700 /home/alice/pfs /home/alice/mount
```

On **B**, start the replica in the foreground.

```sh
pulsarfs replica /home/alice/pfs/volume test
```

On **A**, start the primary.
Open the SSH tunnel.
Keep the tunnel open.

[OpenSSH forwards two Unix sockets](https://man.openbsd.org/ssh).
The `-L` option sends replication data from A to B.
The `-R` option sends requests from B to A.

```sh
pulsarfs primary /home/alice/pfs/volume test /home/alice/pfs/pair.sock &
ssh -N -o ExitOnForwardFailure=yes \
  -L /home/alice/pfs/pair.sock:/home/alice/pfs/volume/replica.sock \
  -R /home/alice/pfs/api.sock:/home/alice/pfs/volume/api.sock alice@machine-b
```

Open a new terminal on each computer.
Run the applicable command on each computer.

```sh
# On A
pulsarfs mount /home/alice/pfs/volume/api.sock /home/alice/mount
# On B
pulsarfs mount /home/alice/pfs/api.sock /home/alice/mount
```

1. Create a file on mount A.
2. Append text to the file on mount B.
3. Read the file again on mount A.

To check blocking locks from the project directory on each computer,
create a test file and take an exclusive lock on A.

```sh
touch /home/alice/mount/lock-test
python3 -S tests/locks.py hold /home/alice/mount/lock-test flock
```

Once A prints `locked`, run the same Python command on B. It prints
`ready` and waits. Stop the holder on A with Ctrl+C. B should print
`locked`. Stop B and repeat with `lockf` in place of `flock` on both
computers to test POSIX locks. Remove the test file when finished.

To stop the test, run `fusermount3 -u /home/alice/mount` on each computer.
Then close the SSH tunnel.
Stop the services.
Before you restart the tunnel, make sure that the previous socket paths are available.

## Automatic promotion

With the `primary` and `replica` commands, you assign the roles.
With `pulsarfs node`, either copy can become primary. If the primary stops,
the other copy takes over and serves all confirmed data after about five seconds.
A slow disk adds the time to synchronize a few small files.
A third service, the witness, has a vote but stores no files.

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
instance of a slot against an empty directory.

The [Docker manager quorum](https://docs.docker.com/engine/swarm/admin_guide/#maintain-the-quorum)
controls Swarm management. With three managers, it takes two to change
Swarm state. PulsarFS counts only A, B and C for this pair. It never uses
Docker leadership, manager availability or scheduling as a grant or fence.
A running pair can keep writing during a Docker election. A healthy Docker
quorum cannot authorize a write to an isolated copy.

To try the services on one computer, use one directory. This exercises the
protocol but provides no protection against host failure.

```sh
lab=$(mktemp -d)
pulsarfs witness "$lab/c" test &
pulsarfs node "$lab/a" test a "$lab/b/peer.sock" "$lab/c/witness.sock" &
pulsarfs node "$lab/b" test b "$lab/a/peer.sock" "$lab/c/witness.sock" &
sleep 5
pulsarfs status "$lab/a/api.sock"
pulsarfs status "$lab/b/api.sock"
# role=primary term=1 primary=a seq=0 confirmed=0 access=write reason=""
# role=replica term=1 primary=a seq=0 confirmed=0 access=none reason=""
```

On different computers, forward `peer.sock` of each copy to the other one and
`witness.sock` to both, [as with fixed roles](#test-on-two-computers).
Keep these sockets private.

### Submit changes through either copy

Each node exposes `submit.sock` for direct file operations. In the lab,
try these commands with both copies online.

```sh
pulsarfs create "$lab/a/submit.sock" notes
pulsarfs append "$lab/b/submit.sock" notes first
pulsarfs append "$lab/a/submit.sock" notes second
pulsarfs cat "$lab/b/submit.sock" notes
```

The replica relays a request once over the peer tunnel with the pair,
membership and current term. The primary orders local and relayed operations
in one queue. Only the primary validates a change. Loss of the return path
can leave the outcome unknown. The relay never retries a write. Use
`api.sock` for local diagnosis and HA discovery. Direct file operations
on that socket still require the local node to be primary. Status always
describes the local node.

### Follow the primary from a mount or Docker

On **every eligible client host**, provide independent private routes to the
two `api.sock` sockets. A route can be local or an authenticated SSH stream
forward. Keep each local socket path stable across tunnel restarts. A third
Swarm node needs both forwards and no local copy. Use the same unique pair
name everywhere, with the socket for A first and B second. For example, with
the lab above, choose one of these commands per mount point.

```sh
mkdir "$lab/mnt"
pulsarfs mount --ha test "$lab/a/api.sock" "$lab/b/api.sock" "$lab/mnt"
# Or, on each Swarm node with the two forwarding paths shown here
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
when the primary permits writes, including [with the witness](#continue-with-one-copy).
An unavailable or reclaimed open inode causes an error such as `ESTALE`.
Reopen the intended file after checking its identity.

Each HA RPC has a nine-second budget, including discovery and retries.
A probe has up to 750 ms. Reads can retry automatically. If discovery
cannot find a usable primary, the client returns `EHOSTUNREACH`.
**A lost reply to a change means the result is unknown.** The client
returns `EIO` and never automatically repeats an uncertain create, append
or rename. Wait for recovery and check the confirmed contents before
issuing a new operation. An application retry is a separate request.

### What each copy can do

`status` works on both copies at any time.

| `access` | Meaning |
| --- | --- |
| `write` | Changes are possible. With `copies=2`, each change is stored on both copies before the answer. With `copies=1`, the [degraded mode](#continue-with-one-copy) is active. |
| `read` | Reads show the confirmed data. HA mounts refuse changes with `EROFS`. Direct changes can return `EIO`. |
| `none` | This copy is not the primary, or it cannot prove which data is confirmed. `reason` explains why. |

### Storage quorum and fencing

A candidate stores its own vote and needs at least one other durable vote
in the same term. A voter writes the pair, slot, configuration, term and
chosen primary with a checksum, file sync, atomic rename and directory
sync before granting the vote. Every two-vote majority intersects every
other one. The common voter either gives up its own leadership or waits
out its promise to the previous primary before voting for a different one.
A rebooted voter conservatively waits a full promise interval for a foreign
primary. An explicit release closes that term durably.

Promises last 5 seconds. The primary renews every second and stops counting
a vote 4.5 seconds after **sending** the request. It checks the majority
again at the end of promotion and before reporting success. Expiration
requires a fresh election. A delayed renewal cannot revive an expired lead.
Replication checks the session term on receipt and before acknowledgment.
In degraded mode C orders its durable proof and permission changes with
votes. A reply already sent can arrive late. Its delivery time does not
determine the order of writes.

This assumes trusted, authenticated private tunnels, one live instance
and one non-rollback disk per slot, correct durable syncs and Linux
`CLOCK_BOOTTIME` advancing through suspension. Over a promise interval,
4.5 seconds on the primary must elapse before 5 seconds on a voter.
Do not freeze or restore VM clocks or snapshots. The degraded time limit
also needs a reliable wall clock on C. Network delays, one-way cuts, process
pauses and crashes can stop service. Cloned voters, malicious peers and
correlated disk loss are outside this model.

**Choosing a copy.** A candidate verifies its local journal, checks that
the reachable peer's head is an identical prefix, and compares sequence
numbers and digests against the proofs. An equal sequence with a different
digest is a conflict. An older copy waits for the newer one. A proof or
a peer head is needed even for an empty tree. After compaction, identical
heads on both copies can supersede an obsolete proof outside retained
history. An uncertain tail from a former primary stays hidden until
confirmed. C stores evidence only and cannot reconstruct lost bytes.

### Recovery objectives

These are targets for a single failure with responsive disks, a small
journal, healthy remaining links and a verifiable current copy. Allow extra
time for verification, tunnel recovery, blocked I/O and copying missing
data. RPO counts acknowledged changes. An interrupted request can still
appear once.

| Availability and policy | Recovery time objective (RTO) | Recovery point objective (RPO) |
| --- | --- | --- |
| A and B synchronized, C lost | No planned interruption to writes or reads | Zero |
| Strict mode, one data copy lost | Confirmed reads continue or resume within 12 s of primary loss. Writes wait for both copies and catch-up. | Zero for either single data disk loss |
| Degraded mode allowed, one current copy and C | Continue or resume reads and writes within 12 s of loss, while limits permit | Zero for the initial failure. If the remaining disk is then lost, all unreplicated changes are at risk, up to the configured count if set. The time limit bounds admission. Exposure lasts until catch-up. |
| Degraded allowance exhausted or denied | Confirmed reads only. Writes wait for catch-up or renewed permission with C. | Same exposure for changes already accepted on one disk |
| No majority or unverifiable history | No bounded recovery time. Restore a majority and a provably current copy. | No additional acknowledged changes. Existing exposure depends on the last mode. |

### After a failure

Restart the stopped service with the same command. You do not have to change
any file. The current primary keeps its role and brings the other copy up to date.

- If the old primary stored a change but could not send it, the client got an
  error. The new primary hides this change, because it does not have it. When
  the old primary returns, the change is added once. Before you repeat an
  append, wait for `access=write` and read the file.
- After an interruption during a promotion, the next start holds a new election.
- **If the last primary restarts alone, its last change can be uncertain.** If
  the witness has a proof of it, reads resume. If not, `status` shows
  `uncertain history` until the other copy starts. The primary sends proofs every second.
- If the copies have different histories, neither is changed or elected.
  Keep both journals for diagnosis.
- If a copy is `damaged`, keep its directory and start the intact copy.

Limits of this version:

- An election needs a proof on the witness or the other copy. Start all three
  services the first time, and both copies after you replace the witness.
- With both copies online, the witness can lack changes from the last second, or
  from the time that it was offline. It cannot detect the loss of these changes if you restore an old
  backup of a copy. **Never roll back a live voter or its ballot.**
- You cannot run `pulsarfs reclaim` with elected roles.

### Continue with one copy

By default, changes need both copies. This is the strict mode. To let the
remaining copy accept changes together with the witness, allow the degraded mode
on the current primary. Set a time limit and, if necessary, a maximum number of changes.

```sh
pulsarfs degraded "$api" allow 4h          # s, m, h or d
pulsarfs degraded "$api" allow 4h 10000    # At most 10,000 changes
pulsarfs degraded "$api" deny              # Back to the strict mode
```

> **In degraded mode, new changes are on one disk only.** The witness stores no
> files. If this disk fails before the other copy returns, all changes since the
> loss of the other copy are lost, even after a successful `fsync`.

The witness stores this setting for the pair, so that it stays valid after a restart or a
promotion. You can only change it while the primary can contact the witness.

| Operation | Strict mode, or both copies online | Degraded mode with one copy |
| --- | --- | --- |
| `write`, create, rename, delete, `chmod` and other changes | Success means that the change is on both disks. | Success means that the change is on the disk of the primary, and its proof on the disk of the witness. |
| `fsync`, `pulsarfs sync` | Success means that all earlier changes are on both disks. | Success means that all earlier changes are on the disk of the primary, and their proof on the witness. |
| `pulsarfs compact` | Needs both copies. | Not available. |

After an error (`EIO`), the result of the change is uncertain, as in strict mode.
The change can appear later, but only once.

The proof identifies the current copy. The other copy cannot become primary while it
lacks the last change, not even with the vote of the witness. Its `status`
then shows `too old`. Start the current copy.

Use these fields of `pulsarfs status` to monitor the primary:

- `copies` is 2 while both copies store each change, and 1 if only the primary does.
- `unreplicated` is the number of changes that would be lost with the disk of the
  primary. It can include up to one second of changes that both copies already have.
- `degraded` is `off`, `allowed`, `active` (one copy has changes that the other
  one lacks) or `expired` (a limit has been reached).

Changes stop with `EIO` in these cases. Reads continue in the first two.

- You run `deny`. Changes made earlier stay valid.
- A limit is reached. Time and changes count from the first change on one copy.
  The time uses the clock of the witness, also while the services are stopped.
  To continue, allow a higher limit. It still counts from the same change.
- The witness does not answer. New changes stop at once, and reads
  within five seconds. Both resume when the witness returns.

When the other copy returns, the primary sends the missing changes and requires
both copies again. You do not need a command. The limits then start again, but the
degraded mode stays allowed for the next failure until you run `deny`.

**A copy can return with a change that nobody confirmed**, if it was the primary
and failed during that change. If the other copy has accepted changes since
then, the histories differ. The primary then shows `divergent` and continues with
one copy within the limits. To restore two copies, stop the returned copy,
rename its directory to keep it, and start the same command with an empty
location. It receives all data from the primary. This empty-directory
procedure applies only to the initial generation. For a reconfigured pair
see [Move a voter](#move-a-voter-to-another-host).

### Move a voter to another host

A placement change is an **offline operation**. Use the same binary version
on all voters. This version reads the previous ballot format and extends
the voter protocol. Stop all three before upgrading. Keep a backup of
all three directories together. Do not mix voter versions or downgrade.

1. With both copies synchronized, stop clients, then stop all three voters.
   Disable automatic restarts and fence the retired hosts from the storage
   network. Wait at least five seconds. Never run two copies of a voter.
2. Move each affected private directory intact to its new host, including
   the mandate, proof and any degraded policy. Preserve the A, B and C slot
   of each directory. Exclude stale Unix sockets. This procedure requires
   the original state of every voter.
3. On **each** host run the following command against its local directory.
   Use the same unique pair and three distinct host identifiers in A, B, C
   order. A new pair starts at generation zero. Increase the generation
   for every change of membership.

   ```sh
   pulsarfs reconfigure "$dir" test 1 data-east data-west manager-north
   ```

4. If interrupted, repeat the same command with the same arguments on all
   three. Never roll back a directory. Update the authenticated forwards,
   restart the voters and verify one primary and `copies=2` before restarting
   clients. Check host placement yourself. The labels identify the agreed
   configuration and do not authenticate the physical machines.

The generation occupies the high 32 bits of the term. The low 32 bits count
elections and cannot wrap. A change clears the previous vote and preserves
the journals and proofs. Different generations or host lists cannot vote,
relay or replicate together. Empty replacement directories start at generation
zero and cannot join a reconfigured pair. For an irrecoverable disk failure
in such a pair, keep the surviving state for manual recovery.

### Convert fixed roles

Stop the clients and both services. Back up both directories. Then start the
witness and run `pulsarfs node` with each existing directory: `a` for the primary
and `b` for the replica. The files, sequence numbers and `format` stay the same.
Each directory now also contains the files `mandate` and `proof`. Fixed-role
commands and earlier versions refuse this directory, so that they cannot bypass a vote.
Never delete or clone these files. For a planned migration, follow
[Move a voter](#move-a-voter-to-another-host).

## Docker Swarm volumes

The `pulsarfs` [Docker volume driver](https://docs.docker.com/engine/extend/plugins_volume/)
runs on each Linux host. It mounts PulsarFS once and gives Docker a separate
directory for each named volume. The driver reports `global` scope.
A task that moves to another node can read the same files there.

For elected roles, [start the driver with both API sockets](#follow-the-primary-from-a-mount-or-docker)
on each eligible node. The driver follows promotions without remounting.
It can attach an existing named volume during a read-only outage. A missing
namespace or volume then requires a write and is refused. The same applies to
a driver that started during the outage and could not
[register its node](#volumes-in-use) yet. The driver checks
the mounted directory against the primary before returning a bind path.
A detached or replaced mount requires restarting the driver after recovery.
For fixed roles, use the single-socket setup below.
Each named volume has [its own limits](#volume-limits), which its containers
see in `df`.

### Start the driver on each node

Use a test Swarm with rootful Docker Engine and no user namespace remapping.
The driver must run as root. Containers can use any
[UID and GID](#owners-and-permissions).
The containers do not need privileged mode, a Docker socket, or a FUSE device.

1. Start the storage services and SSH tunnel as in
   [Test on two computers](#test-on-two-computers).
   Stop before the `pulsarfs mount` commands.
2. On each node, select the API socket for the **same primary**.
   Keep the sockets and their parent directories private.
3. Run the following commands from the project directory on each node.
   Keep the driver in the foreground.

```sh
# On A
api=/home/alice/pfs/volume/api.sock
# On B, use api=/home/alice/pfs/api.sock

sudo mkdir -p /run/docker/plugins /srv/pulsarfs
sudo target/release/pulsarfs docker "$api" /srv/pulsarfs
```

Use an empty mount point. The driver creates
`/run/docker/plugins/pulsarfs.sock` with mode `0600`.
Docker [discovers the driver by the socket name](https://docs.docker.com/engine/extend/plugin_api/#plugin-discovery).
An optional last argument sets a different socket path.
For automatic startup, start the driver after the storage services and
tunnel are ready and before Docker starts the containers.

### Deploy the example

On each node, run `docker info --format '{{.Plugins.Volume}}'` and check for
`pulsarfs`. On the manager, replace `machine-a` and `machine-b` with the names
from `docker node ls`. Give the label only to nodes that use this storage pair.

```sh
docker node update --label-add pulsarfs=lab machine-a
docker node update --label-add pulsarfs=lab machine-b
docker stack deploy -c examples/swarm.yml lab
docker stack ps lab
docker service logs lab_writer
```

[The example](examples/swarm.yml) starts one writer on each labeled node.
Each writer appends its host name to `/data/writers` in the volume `lab_shared`.
The last writer reads both names. Use `driver: pulsarfs` and `nocopy: true`
in your stack to prevent Docker from copying image files into the volume.

You can also create a volume directly on a node with the driver.

```sh
docker volume create --driver pulsarfs notes
docker volume inspect notes
docker run --rm \
  --mount type=volume,source=notes,target=/data,volume-driver=pulsarfs,volume-nocopy \
  busybox:1.37 sh -c 'echo hello >> /data/note'
```

Set the limits of a new volume with the options `size` and `inodes`.
In a stack, put them under `driver_opts` as in the example.
Without these options, a volume gets 64 MiB and 4,096 inodes.

```sh
docker volume create --driver pulsarfs -o size=10G -o inodes=100000 media
docker run --rm --mount type=volume,source=media,target=/data,volume-nocopy \
  busybox:1.37 df -h /data
pulsarfs limit "$api" /.pulsarfs-docker/media 20G 200000   # Change them later
```

The driver returns an error if you request different limits for a volume that
already exists. Use `pulsarfs limit` instead.

By default, only root in a container can use a new volume. Set the initial
owner and mode of its directory with the options `uid`, `gid` and `mode`.
For example, a service with `user: "1000:1000"` can use this volume.

```sh
docker volume create --driver pulsarfs -o uid=1000 -o gid=1000 -o mode=0750 app
docker run --rm --user 1000:1000 \
  --mount type=volume,source=app,target=/data,volume-nocopy \
  busybox:1.37 sh -c 'umask 077; echo secret > /data/note'
```

The defaults are UID 0, GID 0 and mode `0700`. The options accept only numbers.
The rights apply when the driver creates the volume. For a volume that
already exists, the driver keeps the current rights and logs any difference.
Change them with `pulsarfs chown` and `pulsarfs chmod`, for example on
`/.pulsarfs-docker/app`. Root in a container without `cap_drop` can bypass the
permissions in its volumes, as with local volumes.

Volumes from earlier versions keep their files but continue to share the
limits of the root volume. You can increase these with `pulsarfs limit "$api" /`.
To give such a volume its own limits, create a new one and copy the files.

### Stop the example

Run `docker stack rm lab` on the manager. The volume and its files remain.
The driver reserves `/.pulsarfs-docker/<volume-name>` in the shared tree.
Use unique names for unrelated services.

The driver refuses to remove a nonempty directory. After you empty a test
volume, you can run `docker volume rm` with its name on one node. This fails
while a container on any node [uses the volume](#volumes-in-use).

Stop the driver with Ctrl+C or SIGTERM after all its containers stop.
It removes the socket and unmounts the file system.
If the driver crashes, check that it has stopped before you unmount the
old mount point and remove the stale plugin socket. Then start it again. The
containers that used the old mount must also start again.

### Volumes in use

Both copies record which containers of each node use a volume. Mounting and
unmounting are safe to repeat. The primary refuses to remove or rename a volume, with
`EBUSY`, in these cases. The error message of the driver names the nodes.

- A container on any node still uses the volume, also if its driver has stopped.
- **The use cannot be verified.** After a promotion or a restart of the
  primary, each registered node must first report its containers. The drivers do
  this every 10 seconds. A stopped or lost node therefore delays the removal of
  *all* volumes until it returns or you [exclude it](#exclude-a-lost-client).

If Docker unmounts a volume while the primary cannot accept changes, the
driver saves this on the local disk and reports it later. Until then, the volume stays in use.
During such an outage, a registered node can also mount an existing volume. No
volume can be removed until this node has reported again.

The driver keeps its node ID and the list of containers in the directory
`<mount point>.state`, for example `/srv/pulsarfs.state`. Keep this directory on
a disk that survives a restart, and never copy it to another computer.
After a restart of the computer, the driver knows that the old containers
have ended. A driver that stops without any container removes its registration.

Use `pulsarfs sessions "$api" /.pulsarfs-docker/app` to show the nodes that use
a volume. To exclude a lost node, run `pulsarfs fence` with its `node` ID. This also
frees its volumes and locks. If the node returns, stop its containers and restart the driver.

If a container ended while the driver was not running, Docker may not repeat the
unmount request. The volume then stays in use until the computer restarts. To
correct this earlier, stop all containers of this node that use PulsarFS and
stop its driver. Delete the state directory, exclude the node, and start the driver.

## Data storage and recovery

### Upgrade an existing volume

Stop the clients, unmount the file systems and stop both services before
you replace the executable files. Use the same version on both computers,
including the Docker drivers. The socket protocol (`PF12`) rejects
earlier versions before the primary records a change that an older
replica cannot process.

This version can read existing journals and checkpoints without conversion.
While a Docker node is registered, checkpoints use `PulsarFS/9`. Earlier
versions cannot read them, or replay the records of nodes and exclusions.
Volumes that containers use are only known from the first start of this version's drivers.
New files record their owner, and checkpoints that contain an owner use
`PulsarFS/8`. Earlier versions cannot replay these records or read these
checkpoints. Existing files keep their mode and
[have no owner](#owners-and-permissions) until you change it. The Docker driver
shows them as owned by root. To use an existing volume with another user,
run `chown -R` once in a container as root. Mounts started by root
now also accept other users, so check the modes of existing files first.
Without owners, volumes with their own limits use `PulsarFS/7`. Versions without
limits per volume also refuse a directory that contains `.live-0` or `.live-1`.
In other cases, the older formats below still apply.
Earlier versions cannot replay lock records. While lock sessions exist,
compaction uses `PulsarFS/6` checkpoints to preserve their state.
If no lock sessions exist and you [discard old digests](#limit-the-digest-history),
the volume uses `PulsarFS/5` checkpoints. Earlier versions cannot read them.
If you keep the full history, the first deleted inode that is freed
changes the next checkpoint to `PulsarFS/4`. Versions without automatic
reclamation cannot replay the record that frees it. Versions without any
reclamation support cannot read the new checkpoint.
Until then, checkpoints keep the `PulsarFS/2` format for volumes without
symbolic links and `PulsarFS/3` for volumes with symbolic links, including
deleted links. Versions without symbolic links cannot replay a symbolic
link record or read a `PulsarFS/3` checkpoint.
Versions without hole punching cannot replay a hole punch record.
Versions without hard links cannot replay a link record or load a
checkpoint that contains multiple names for one file.
Versions without checkpoint support cannot open a volume after the first
compaction of a nonempty journal. **To keep the option to return to an
older version, back up both volume directories while the services are stopped.**

### Reclaim deleted files

PulsarFS frees a deleted file automatically on both computers. This occurs
when the file has no name and no mount has it open. You do not have to stop
a service or unmount a file system. The same rule applies to files replaced
by a rename, deleted directories and deleted symbolic links.

For example, an application on A has a file open and you delete the file
on B. The application can still read and write the file. The file counts
against the quota until the application closes its last descriptor.
Then the space is available on both mounts. Linux reports the close to
PulsarFS in the background, so allow a short delay after `close` returns.

Run `pulsarfs quota "$api"` to see the space that open files still hold.
The totals include the root directory.

```text
bytes=5 inodes=2 unlinked_bytes=5 unlinked_inodes=1
```

Each mount tells the primary which files and directories it has open.
It repeats the full list every 10 seconds. The following limits apply:

- **If a mount cannot contact the primary for 60 seconds, the primary
  treats its files as closed.** A deleted file that was still open on that
  mount can then be lost. The application gets the error `ESTALE`. Files
  that have a name are not affected.
- If a mount process crashes, its deleted files are freed after 60 seconds.
  A normal unmount frees them immediately.
- After the primary restarts, it waits 60 seconds before it frees files
  created before the restart. Mounts use this time to report their open files.
- If the replica is offline, the primary keeps the space in use. It tries
  again after 15 seconds, or as soon as another request reaches the replica.
- A working directory or an `O_PATH` descriptor does not keep a deleted
  file or directory. PulsarFS never assigns an inode number again.

You can also free all deleted files while the primary is stopped, for
example to skip the wait after a restart. Unmount every client on both
computers first, because this command ignores open files and clears all locks.

```sh
pulsarfs reclaim "$lab/a" test "$lab/b/replica.sock"
```

Use the same arguments as for `primary` and keep the replica online.
The output shows the bytes and inodes freed by this run. If the connection
fails, repeat the command before you restart the primary. A retry can
report zero if the first attempt already recorded the change on A.

Reclamation frees logical quota. Earlier journal records and checkpoints
can still occupy disk space. To remove them, [compact the journals](#compact-the-journals)
when the services are online.

### Compact the journals

Each change adds a file to each journal. If you frequently overwrite data,
you can reduce disk use and startup time with this command on A.

```sh
pulsarfs compact "$api"
```

Keep both services online. Run the command when the system is quiet.
The primary queues other requests until the operation finishes.
Leave enough free space on **each** disk for a new checkpoint while the
previous checkpoint, working files and journal are still present.
The services stream the data and build a [block index](#1-storage) in memory.
The old index remains in use until the new checkpoint is durable.
The timeout for each computer is 120 seconds, plus one second for each 8 MiB of
logical data. Meanwhile, opening files and lock requests fail with `EIO` after
15 seconds, and other requests after 120 seconds. Stop the applications before
you compact large volumes on slow disks.

1. A synchronizes B and checks that both services have the same journal history.
2. B saves a checkpoint in a temporary file. It synchronizes the file,
   replaces the volume's `format` file and synchronizes the directory.
   Then it removes the covered journal files, switches to the new checkpoint
   and discards the old working files.
3. After B confirms completion, A does the same steps. The next change
   uses the next sequence number.

The checkpoint contains the directory tree, allocated blocks and the
retained journal digests. Holes use no blocks. The checkpoint also keeps
deleted inodes that applications still have open.
Both computers now read unchanged blocks directly from their own `format`
file. Changing one byte of a large file puts only the affected 4 KiB block
in the working directory. Later changes to that block use the same copy.
The journal still records each change. The next compaction combines the
unchanged and modified blocks into one new checkpoint.

Compaction does not free logical quota. A small journal can grow on disk
after compaction. If the disk has no space for the checkpoint, compaction
fails and the service keeps the existing journal.
A history of more than 4,194,304 digests requires a
[limit](#limit-the-digest-history).

If the command fails, check that both services are running and have
free disk space. Restart a stopped service and run the command again.
You can safely repeat it even if only one service finished.
Keep the `format` file with the remaining journal files in each backup.

### Limit the digest history

By default, `compact` keeps all available digests. Each change adds 32 bytes
to the history, even if you overwrite the same file. You can limit the
history in memory and in the checkpoints on both computers.

**Discarding a digest is permanent.** A needs the digest at the last
sequence number in a nonempty backup of B to check that backup. Record
the sequence number when you make a backup. Before you set a limit, check
the current sequence number on A with `pulsarfs history "$api"`.
To keep a specific backup usable, pause writes while you check and compact.
Subtract the backup sequence number from the current sequence number and
add one. Keep at least that many digests.

For example, at sequence 10,000, keep the last 1,024 digests.

```sh
pulsarfs compact "$api" --keep-digests 1024
pulsarfs history "$api"
# seq=10000 checkpoint=10000 first_digest=8977
```

- `seq` is the latest change. `checkpoint` is the last change in the
  checkpoint, or zero if there is no checkpoint.
- `first_digest` is the oldest change that A can verify. It is zero on
  an empty volume. In this example, A can check a backup at sequence 8,977.
  It refuses a nonempty backup at sequence 8,976 or earlier.

Use a positive count. The limit applies only to this run. New changes
add digests until you run the command with a limit again. A larger count
cannot restore earlier digests. If a command fails, retry with the same
count. Compaction does not change file contents or sequence numbers.

If B is too old, A returns `EIO` and logs the two sequence numbers.
Keep the old volume intact. Restore a more recent backup of B if available.
If you have verified that A has the correct data, you can instead start B
with a new volume directory and the same pair identifier. Point A at the
new replica socket and run `pulsarfs sync "$api"`. An empty replica of
the same pair can receive the checkpoint and all later records.

### How the primary processes a request

1. A compares the journal on B with the start of its local journal.
   Each record contains a BLAKE3 digest.
   The digest depends on the previous digest and the operation.
   A and B use the pair identifier to calculate the initial digest.
2. A sends missing records to B before it processes the request.
   If B is behind the checkpoint on A, A first sends the checkpoint.
   B checks that the checkpoint extends its local history and saves it
   before it accepts the remaining records.
   For each change, A writes the record to a temporary file and synchronizes the file.
   A publishes the record with its sequence number in the file name.
   Then A synchronizes the directory.
   B does the same steps.
3. B sends the sequence number and the digest to A.
   A reports success only if the two values agree with its local record.
   When a write returns success, the data is on the two disks.
   This occurs before the application calls [`fsync`](https://man7.org/linux/man-pages/man2/fsync.2.html).

### If the computers cannot communicate

This section applies to fixed roles. [Elected roles](#automatic-promotion) have other rules.

If A cannot contact B, A continues to serve reads to all clients connected to A.
You can open, list and read files, and check the quota. A returns `EIO` for
all changes, `fsync`, `pulsarfs sync` and `pulsarfs compact`.
The primary and the replica keep their roles.

Reads show the last state that both computers confirmed. If B did not
acknowledge a change before the interruption, its result is uncertain.
A hides this change until B confirms it.

A returns `EIO` for reads in these cases:

- **A restarted and has not contacted B since then.** A cannot tell if B
  confirmed the last record in its journal. A new mount also needs
  confirmed data.
- B has a different journal or an incompatible version. An operator must
  correct the problem.

Normal operation resumes automatically after B returns. Each change and each
`pulsarfs sync` tries to contact B and first sends the missing records.
After a failed attempt, reads wait 15 seconds before they try again. If B's
computer does not respond at all, an attempt can delay other requests by
several seconds.

**Before you try an append operation again, run `pulsarfs sync` with the API
socket path until it succeeds. Then read the file.**
A can publish a record immediately before a network interruption.
The client can get an error, but the file can contain the new data after recovery.

### When the services start again

Each service reads its entire checkpoint once to verify it and index its
blocks. The same check runs when a replica receives a checkpoint.
The service removes any remaining records covered by that checkpoint and
replays all later records. Only blocks changed by those records need space
in the working directory, `.live-0` or `.live-1`. A new start always rebuilds
this directory, so you do not need to back it up.

The service also verifies each group of shared blocks when it reads them.
If the data has changed on disk, the read returns `EIO` and compaction
cannot copy the damaged group into a new checkpoint.
The service stops if a checkpoint or record is incorrect or a sequence
number is missing between records.
If B has more records than A, A stops automatic recovery.
A also stops automatic recovery if the journals have different records
at the same sequence number or if B is nonempty and its last sequence
number precedes the [first retained digest](#limit-the-digest-history) on A.

Keep the two volumes for diagnosis.
Do not change the journal files while the services operate.

## Tests

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
sh tests/fuse.sh target/release/pulsarfs
```

The Rust tests include concurrent access, a missing acknowledgment, reads
during a replica outage, and a restart of the two services.
They also send raw FUSE messages to two mounts of the same volume.
`cargo test two_mounts_follow_promotion` interrupts a numbered append after
replication, removes the primary's socket forward, checks both open handles
and mounts a third client. It exercises strict mode, a two-change degraded
allowance and recovery with both copies.
`cargo test the_holder_is_excluded` takes a `flock` and a POSIX lock in two
tests. It replaces the primary, cuts off the holder, excludes it and
lets it return. The Docker tests in `src/docker/tests.rs` restart a
driver, the primary and a node while a container uses an empty volume. They use a real
primary and replica, but no Docker daemon.
The other tests include hard links, symbolic links, path traversal limits, sparse
files, limits per volume, owners and permissions, quota reclamation, journal corruption, interrupted compaction,
recovery from the oldest verifiable backup and refusal of older backups.
One test fills a volume with 128 MiB and 5,000 files, writes to a second one,
and checks both after compaction, a restart and a transfer to a new replica.
It also verifies that both working directories remain empty after these reads.
It needs about 1 GiB in `TMPDIR` and takes one to two minutes on a slow disk.
The tests in `tests/failover.rs` run two copies and a witness. Run
`cargo test --locked --test failover` to exercise isolation of each voter,
asymmetric links, loss of all links, concurrent submissions through both
nodes, and an offline change of placement. The debug tests suspend a
process after replication but before its client reply, promote the other
copy and check the term after restarting the old primary. They stop the
primary before and after replication and after the answer to the client, with
each copy as primary, and measure the time until reads resume. They also
interrupt each step of a promotion, suspend a primary during an election, and
start old, empty and damaged copies. They also write on one copy in degraded mode,
restart it, offer the outdated copy to the witness, stop the witness, and reach each limit. The tests that stop a process at an exact
step need a debug build. In release builds, Cargo omits them. These tests use
`/dev/shm` if it exists. Set `TMPDIR` to run them on a disk.
The last command uses two temporary mounts. It checks lock conflicts,
shared access, independent ranges, blocking calls, interrupted waiters,
holder exit and recovery after a broken connection. It checks the limits and `df` of
two volumes. It fills the root volume,
deletes the file while the other mount has it open and uses the space again. One cycle
restarts the primary and waits about one minute. The command requires FUSE,
Python 3 and `fallocate` from util-linux. The test also
checks `SEEK_DATA` and `SEEK_HOLE` on a mount. Run it as root to also check
that Linux refuses access to other users on both mounts.

To test a Swarm with the driver on the manager and both test nodes, run
`sh tests/swarm.sh machine-a machine-b` on the manager.
The test runs a service as UID and GID 1000 without capabilities. It creates a
file with mode `0600` on the first node. Then the test moves the service to the
second node, and checks the value, owner, mode and write access. On both nodes, a
service with UID 2000 must not be able to read, change or delete the file.
At the end, the test removes the file, services and volume.

On an isolated test Swarm with `--ha` and strict mode, optionally run
`sh tests/swarm.sh machine-a machine-b /path/to/outage-hook`. Supply an executable
for the test environment. On `stop` it must stop the current primary and its
API tunnel, leaving the other copy and witness online. On `restore` it must
restart both stopped services and wait for `access=write copies=2`. Make
`restore` safe to repeat on error. The test moves the service during the
outage, checks its original file and refusal of writes, then verifies that
writes resume on the second node.

## Limits and proposed changes

This version keeps [data consistent during a network interruption](https://groups.csail.mit.edu/tds/papers/Gilbert/Brewer6.pdf).
A processes only one operation at a time.
For each operation, A must contact B and wait for a reply.
This includes read operations, except [during an outage of B](#if-the-computers-cannot-communicate).

### 1. Storage

PulsarFS keeps file data on disk. Each service holds the directory tree,
digest history, allocation bitmaps and checkpoint index in memory.
The bitmaps use one bit per 4 KiB block. The index groups each file into
256 KiB ranges and skips ranges containing only holes. Each nonempty range
uses 56 bytes for the location, shared blocks and checksum. For one large,
fully allocated file, the bitmap and index together use about 256 MiB per TiB.
Even a small read can require checking up to 256 KiB of checkpoint data.
A mount also keeps the names of each directory while a program has it open.

Each service stores the checkpoint, the journal and the blocks written
since the checkpoint. Rewriting all the data can still fill the working
directory with a full copy. Compaction temporarily needs space for one
more checkpoint. If the journal does not fit on the disk of A, a change
returns `ENOSPC`. If the disk of B is full, changes return `EIO`. A service
stops if it cannot update its working directory. Free some disk space, then
restart it.

Each change adds a file to the journal on disk until you run
[`pulsarfs compact`](#compact-the-journals).
Open file descriptors give access to deleted inodes. These inodes count
against the quota [until the last descriptor is closed](#reclaim-deleted-files).
Each deletion adds a second record to the journal when the inode is freed.

Use [limited compaction](#limit-the-digest-history) to reduce the digest
history.

### 2. Linux compatibility

PulsarFS keeps only one file timestamp, the modification time.
It supports [owners and modes](#owners-and-permissions), but not access control
lists or other extended attributes. A user with access to the sockets
controls the volume.

### 3. Application tests

Tests are necessary to show if PulsarFS is compatible with databases and virtual machines.
Tests for full POSIX compatibility are also necessary.

The proposed tests use real applications to measure `fsync` latency and the
data transfer rate for large files.
They also examine recovery after a crash.
