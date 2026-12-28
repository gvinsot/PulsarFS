# Recover an elected pair

[Documentation](README.md) / [Project](../README.md)

Use `pulsarfs status` on both [API sockets](high-availability.md#what-each-copy-can-do)
to identify the current primary. Set `api` to its socket for administrative
commands. Check [recovery objectives](#recovery-objectives) and
[restart steps](#after-a-failure) first. For fixed roles see [replication](replication.md).

## Storage quorum and fencing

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

## Recovery objectives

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

## After a failure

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
- If a copy is `damaged`, keep its directory and start the intact copy. Then
  [replace the damaged one](#replace-a-lost-disk).

Limits of this version:

- An election needs a proof on the witness or the other copy. The first election
  of a new pair needs all three services. Start both copies after you replace the witness.
- With both copies online, the witness can lack changes from the last second, or
  from the time that it was offline. It cannot detect the loss of these changes if you restore an old
  backup of a copy. **Never roll back a live voter or its ballot.**
- You cannot run `pulsarfs reclaim` with elected roles.

## Continue with one copy

By default, changes need both copies. This is the strict mode. To let the
remaining copy accept changes together with the witness, allow the degraded mode
on the current primary. Set a time limit and, if necessary, a maximum number of changes.

> **In degraded mode, new changes are on one disk only.** The witness stores no
> files. If this disk fails before the other copy returns, all changes since the
> loss of the other copy are lost, even after a successful `fsync`.

Choose one command. Durations accept `s`, `m`, `h` or `d`.

| Policy | Command |
| --- | --- |
| Allow four hours of changes | `pulsarfs degraded "$api" allow 4h` |
| Also stop after 10,000 changes | `pulsarfs degraded "$api" allow 4h 10000` |
| Restore strict mode | `pulsarfs degraded "$api" deny` |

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
- `transfer` and `disk` describe the [replacement of a copy](#replace-a-lost-disk).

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
one copy within the limits. See [Examine a different history](#examine-a-different-history).

## Keep a standby for either copy

A standby is an optional destination for [disk replacement](#replace-a-lost-disk).
It has no vote, client endpoint or write acknowledgment. Its availability
does not enter the calculation of `copies`, a mandate or degraded limits.
Keep the witness independent. A standby can take either data slot, never
the witness slot. Each additional candidate needs a different private disk.

For managed SSH destinations use [node prepare](replace-host.md#prepare-a-standby).
For an existing instance use [its private routes](cluster.md#prepare-a-reserve).
The following procedure is for independently managed forwards.

Use the same build everywhere. Follow the [upgrade precautions](storage.md#upgrade-an-existing-volume)
before upgrading the voters. On the standby host, install the binary and
set `dir` to a new directory on a dedicated Linux filesystem. Provide three
[private forwards](two-hosts.md#test-on-two-computers) at stable paths.
Set `a_peer` and `b_peer` to the two `peer.sock` forwards and `witness` to
the current `witness.sock` forward. Paths are saved as absolute paths.
Do not place these sockets inside the new directory.

With both data nodes online, register a standby for pair `test` and start
its background service. Save the printed disk identifier.

```sh
disk=$(pulsarfs standby prepare "$dir" test "$a_peer" "$b_peer" "$witness" 16M)
pulsarfs standby check "$dir"
pulsarfs standby status "$witness" test
```

Omit `16M` to keep an empty reserve. With a rate, the standby pulls
confirmed data from the elected primary when both copies are synchronized.
The rate bounds snapshot payload in bytes per second per candidate.
Here it is 16 MiB/s. The initial transfer uses the last checkpoint and
later records, or all records if there is no checkpoint. Subsequent
refreshes use missing records when available. Each refresh builds and
verifies a new local checkpoint before replacing the old one. Compaction
during a transfer can force a retry. Allow disk space for both images,
temporary records and changed blocks. Preparation checks write access,
free space (at least 1 MiB), protocol and package version, pair, slot
and disk identities. It does not allocate the future volume in advance.

Repeat the same command to recover a lost reply or restart the service.
The configuration is in `$dir/standby` and diagnostics in `$dir/service.log`.
To supervise it across reboots, run `pulsarfs standby run "$dir"` in
the foreground under your service manager. Stop the background instance
first with `pulsarfs standby stop "$dir"`. Keep using the foreground
command after assignment. It restarts the member with its existing ballot
and files in `$dir/member`.

### Monitor or retire a standby

`standby check` contacts the local service, checks registration and disk
space and reads back the sealed checkpoint if present. For monitoring,
`standby status` queries the witness and prints one line per disk.

| Field | Meaning |
| --- | --- |
| `state` | `online`, `offline` after five seconds without a report, `claimed` during replacement or `assigned-a` / `assigned-b` |
| `preparation` | `empty`, `copying`, `behind`, `ready` or `error` with `reason` |
| `verified_at`, `seq` | Unix seconds and sequence of the last verified image, zero before the first copy |
| `lag` | Changes between this image and the most recent head observed by the standby |
| `free_bytes`, `received_bytes` | Available storage and preload payload received since service start |

Offline measurements are the last report. After a witness restart,
measurements return with the next report. Move the entire witness
directory including `standbys` when [moving a voter](#move-a-voter-to-another-host).
Update the forwards to follow the current roles.

To revoke a reserve, even if it is offline, run the following command.
The standby exits on its next successful contact. Its files remain for
inspection. A claimed disk follows the replacement procedure and cannot
be removed as an unused standby.

```sh
pulsarfs standby remove "$witness" test "$disk"
```

### Replace a failed slot with the standby

**Fence the failed host first.** On the survivor, redirect the failed
slot's peer forward to `$dir/peer.sock` on the selected standby. Ensure
the standby can still reach the survivor and the witness. Wait for the
survivor to be primary. Set `primary_api` to its API socket. To replace A,
use the same command as for a new disk (use `b` to replace B).

```sh
pulsarfs replace "$primary_api" a "$disk"
pulsarfs status "$primary_api"
```

The standby verifies its registration, image checksum and sealed head.
The survivor compares that head with its retained history. A foreign,
damaged, divergent or newer image fails inspection. If the records since
the image still exist, `incremental catch-up` sends just the suffix.
An empty standby or an image older than the survivor's checkpoint gives
`full rebuild required`. The rebuild uses a fresh member directory and
keeps the previous image. This fallback applies only to a sealed reserve.
An arbitrary offline backup still requires a provable prefix.

The witness records the assignment before the new member starts.
If interrupted, repeat `replace` with the same disk. Wait for
`copies=2` and `role=replica` on the replacement before redirecting the
failed slot's client forwards to its new `api.sock` and `submit.sock`.
Only final verification, synchronization and admission give the disk
a vote. Treat `$dir` as a live voter directory from then on.

## Replace a lost disk

For a fresh host, [replace the lost node in one command](replace-host.md).
The following procedure uses a manually prepared disk and existing tunnels.

The primary can rebuild the other copy on an empty disk, whichever of the two is
lost. You need the remaining copy and the witness, but not the old disk. Clients
stay connected. In strict mode, reads continue and changes wait for the new copy.
In degraded mode, changes also continue within the limits.

Set `dir` to a private path on the new disk that does not exist yet, and `peer` and
`witness` to the forwarded sockets on that host. Set `primary_api` to the `api.sock` of
the primary. This example uses the pair `test` and replaces copy `a`.

1. If the primary is lost, wait until the other copy is the primary. If the old
   directory still exists, stop its service and rename the directory.
2. On the new disk, create the directory and start the service. `prepare` prints
   the identifier of the disk. Repeating it prints the same identifier.

   ```sh
   pulsarfs prepare "$dir" test a
   # 211a73c2d9c86d73234e9e8d0e90d01f
   pulsarfs node "$dir" test a "$peer" "$witness"
   ```

3. Check that `status` of the new copy shows `role=new` and this identifier as `disk`.
   Then authorize this disk **on the primary**:

   ```sh
   pulsarfs replace "$primary_api" a 211a73c2d9c86d73234e9e8d0e90d01f
   ```

4. Wait until `status` of the primary shows `copies=2`.

**An empty directory never joins an existing pair without this command.** It has forgotten
its votes, so it could otherwise help an outdated copy to become primary. `replace` needs the
primary, the new copy and the witness online. The new copy must present the given
identifier and the same pair, and must not have been in use as a copy. The survivor
first blocks votes from the peer, then the witness stores the replacement. From
then on, the old disk gets no votes and no data, even if it still
works. After an interruption or an unknown result, run the same command again until it succeeds.

A new copy goes through these steps. It has no vote, serves no client and confirms no
change until the last one.

| `role` of the new copy | Meaning |
| --- | --- |
| `new` | Waits for `replace`. |
| `rebuilding` | Receives the last checkpoint and the later changes, then reads all files back and verifies them. |
| `replica` | Both journals end at the same change. The copy has its vote, and the primary shows `copies=2`. |

A separate thread sends the data, so other requests do not wait for it. Only the
last changes (normally up to 64) are sent between requests. A known copy that returns
with more missing changes is also updated in this way. `pulsarfs compact` fails until
both copies are equal.

To follow or automate a replacement, use these fields of `status` on either side:

- `transfer` shows the bytes done and their total, for example `4194304/7340168`, or `-`.
- `disk` is the identifier of the local disk.
- `reason` shows the last problem of the transfer, for example a full disk.

The transfer continues automatically after a failure:

- **The new copy, the primary or the connection stops.** The next attempt continues with the
  part of the checkpoint that has already arrived, in the file `.transfer`. The checksum covers the
  whole checkpoint. If it is wrong, the transfer starts again from the beginning.
- **The new disk is full.** The copy removes the partial checkpoint, because its votes need some
  space. The primary shows the problem and tries again every few seconds. Add
  space, or prepare another disk.

To send less data, start from a checkpoint of the same pair, for example from a backup on
this host. It is the file `format` in the directory of a compacted copy:

```sh
pulsarfs prepare "$dir" test a /backup/format
```

The primary then only sends the later changes, or a newer checkpoint. The primary
refuses a checkpoint that is older than the [digests that it keeps](storage.md#limit-the-digest-history),
because it cannot prove that the contents belong to its history. Then prepare an empty directory.

Limits:

- The remaining copy must be current. If only the lost disk had the last changes in degraded mode,
  they are lost, and the older copy does not become primary by itself.
- If the witness and one copy are lost together, no majority remains. Keep the
  remaining directory for manual recovery.
- This procedure needs elected roles. With [fixed roles](#convert-fixed-roles), an empty
  primary still refuses a replica that has data (`replica is ahead`).

## Examine a different history

PulsarFS never merges or overwrites a different history. Stop the affected copy and rename
its directory, then [replace it](#replace-a-lost-disk) with an empty one. To see what only one of them
contains, compare the directory that you kept with a stopped copy, or with a backup of its directory:

```sh
pulsarfs diagnose /srv/pulsarfs-kept test /srv/pulsarfs-copy
# dir="/srv/pulsarfs-kept" seq=3 checkpoint=2 first_digest=1 head=92ab… damage="none"
# dir="/srv/pulsarfs-copy" seq=5 checkpoint=0 first_digest=1 head=07fe… damage="none"
# common=2 relation=divergent files=different
# only="/srv/pulsarfs-kept" seq=3 time=1798416000 change=Write
```

The command verifies the checksums and does not change any file. `common` is the last change in both
histories. The lines with `only` show the later records of each copy, without
names or contents. `relation` is `identical`, `first-is-older`, `second-is-older`,
`divergent`, or `unknown` if the retained digests do not overlap. An older copy
contains nothing that the other one lacks. The result covers only intact records:
if `damage` is not `none`, the history ends before the damaged one.
`files=equal` means that no file, attribute or limit differs: the additional records only concern sessions, locks
and mounts. It is `unknown` after a damage, or if a checkpoint already contains the records to compare.

A `divergent` branch only contains changes that returned an error to the client or changes
that were accepted on one disk in degraded mode. Repeat those that you need
through a mount, then delete the kept directory yourself.

## Move a voter to another host

A placement change is an **offline operation**. Use the same binary version
on all voters. This version reads the previous ballot formats, adds an identifier
for each disk and extends the voter protocol. Upgraded copies keep their votes.
Stop all three before upgrading. Keep a backup of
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
relay or replicate together. An empty directory that you authorize with
[`pulsarfs replace`](#replace-a-lost-disk) takes over the current generation and host list.

## Convert fixed roles

Stop the clients and both services. Back up both directories. Then start the
witness and run `pulsarfs node` with each existing directory: `a` for the primary
and `b` for the replica. The files, sequence numbers and `format` stay the same.
Each directory now also contains the files `mandate` and `proof`. Fixed-role
commands and earlier versions refuse this directory, so that they cannot bypass a vote.
Never delete or clone these files. For a planned migration, follow
[Move a voter](#move-a-voter-to-another-host).
