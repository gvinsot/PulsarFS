# One directory tree on two computers

[Documentation](README.md) / [Project](../README.md)

Applications can write to files on each FUSE mount (*write/write*).
In the fixed-role example below, the primary service on computer A controls
the sequence of all operations. With [automatic promotion](high-availability.md#automatic-promotion),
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
You can also change file owners and [permissions](files.md#owners-and-permissions).
PulsarFS supports [hard links](files.md#hard-links), [symbolic links](files.md#symbolic-links)
and [sparse files](files.md#sparse-files) on both mounts.

FUSE uses direct I/O for file data.
The cache lifetime for attributes is zero.

## Limits and proposed changes

This version keeps [data consistent during a network interruption](https://groups.csail.mit.edu/tds/papers/Gilbert/Brewer6.pdf).
In the fixed-role setup, A processes only one operation at a time.
For each operation, A must contact B and wait for a reply.
This includes read operations, except [during an outage of B](replication.md#if-the-computers-cannot-communicate).

## Storage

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
[`pulsarfs compact`](storage.md#compact-the-journals).
Open file descriptors give access to deleted inodes. These inodes count
against the quota [until the last descriptor is closed](storage.md#reclaim-deleted-files).
Each deletion adds a second record to the journal when the inode is freed.

Use [limited compaction](storage.md#limit-the-digest-history) to reduce the digest
history.

## Linux compatibility

PulsarFS keeps only one file timestamp, the modification time.
It supports [owners and modes](files.md#owners-and-permissions), but not access control
lists or other extended attributes. A user with access to the sockets
controls the volume.

## Application tests

Tests are necessary to show if PulsarFS is compatible with databases and virtual machines.
Tests for full POSIX compatibility are also necessary.

The proposed tests use real applications to measure `fsync` latency and the
data transfer rate for large files.
They also examine recovery after a crash.
