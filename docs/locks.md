# Locks and client sessions

[Documentation](README.md) / [Project](../README.md)

Use [two mounts](getting-started.md#test-the-fuse-mounts) to test locks.
For the commands below, set `api` to the current primary's `api.sock`.
A client session identifies a mount or Docker driver. To change the placement
of a storage voter, see [Move a voter](ha-recovery.md#move-a-voter-to-another-host).

## Advisory file locks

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

With [elected roles](high-availability.md#automatic-promotion), a new primary knows all locks. A
mount continues in the same session and keeps its locks. While `access=read`,
no client can take a lock.

## Exclude a lost client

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
