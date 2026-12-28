# Replication with fixed roles

[Documentation](README.md) / [Project](../README.md)

In the [two-host setup](two-hosts.md), A is always the primary and B is the
replica. Clients contact A for reads and changes. If A stops, service stops
until it returns. For automatic promotion, use [elected roles](high-availability.md#automatic-promotion).

## How the primary processes a request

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

## If the computers cannot communicate

This section applies to fixed roles. [Elected roles](high-availability.md#automatic-promotion) have other rules.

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

## When the services start again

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
number precedes the [first retained digest](storage.md#limit-the-digest-history) on A.

Keep the two volumes for diagnosis.
Do not change the journal files while the services operate.
