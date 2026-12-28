# Data storage and recovery

[Documentation](README.md) / [Project](../README.md)

In these examples, `$api` points to the primary's API socket. The paths in
`$lab` follow the [fixed-role local test](getting-started.md). For elected
roles, follow the [voter upgrade precautions](ha-recovery.md#move-a-voter-to-another-host).
See [replication](replication.md) for journal replay and outage behavior.

## Upgrade an existing volume

Stop the clients, unmount the file systems and stop both services before
you replace the executable files. Use the same version on both computers,
including the Docker drivers. The socket protocol (`PF14`) rejects
earlier versions before the primary records a change that an older
replica cannot process.

[Standbys](ha-recovery.md#keep-a-standby-for-either-copy) use an additional
versioned exchange on private peer and witness sockets. Upgrade all voters
together before using `standby` or `replace`. Older services lack the disk
inspection message. The separate witness registry is independent of the
existing ballot, proof and journal encodings. Upgrade all instances
together as well. Their internal reports now include standby health and the
roles of [automatic recovery](pool.md). An existing instance keeps its fixed roles.
A directory of a pool stores the composition with its vote, so earlier versions refuse it.

This version can read existing journals and checkpoints without conversion.
While a Docker node is registered, checkpoints use `PulsarFS/9`. Earlier
versions cannot read them, or replay the records of nodes and exclusions.
Volumes that containers use are only known from the first start of this version's drivers.
New files record their owner, and checkpoints that contain an owner use
`PulsarFS/8`. Earlier versions cannot replay these records or read these
checkpoints. Existing files keep their mode and
[have no owner](files.md#owners-and-permissions) until you change it. The Docker driver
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

## Reclaim deleted files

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

With fixed roles only, you can free all deleted files while the primary is stopped, for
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

## Compact the journals

Each change adds a file to each journal. If you frequently overwrite data,
you can reduce disk use and startup time with this command on A.

```sh
pulsarfs compact "$api"
```

Keep both services online. Run the command when the system is quiet.
The primary queues other requests until the operation finishes.
Leave enough free space on **each** disk for a new checkpoint while the
previous checkpoint, working files and journal are still present.
The services stream the data and build a [block index](architecture.md#storage) in memory.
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

## Limit the digest history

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

With fixed roles, if B is too old, A returns `EIO` and logs the two sequence numbers.
Keep the old volume intact. Restore a more recent backup of B if available.
If you have verified that A has the correct data, you can instead start B
with a new volume directory and the same pair identifier. Point A at the
new replica socket and run `pulsarfs sync "$api"`. An empty replica of
the same pair can receive the checkpoint and all later records.
