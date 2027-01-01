# Testing PulsarFS

[Documentation](README.md) / [Project](../README.md)

Run commands from the repository root on [Linux with Rust and Cargo](getting-started.md).
The default checks work without a FUSE device, root privileges or a Docker daemon.
Allow about 1 GiB of temporary disk space. Use a short `TMPDIR` path for Unix sockets.

## Local checks

Use a toolchain with rustfmt and Clippy. The documentation check requires
Python 3.9 or later. It validates local Markdown links and headings, and
checks the syntax of `sh` examples without executing them.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
sh scripts/smoke.sh target/release/pulsarfs
python3 scripts/check-docs.py
```

## Build and test with PulsarCD

[PulsarCD Compose configuration](../devops/docker-compose.swarm.yml) defines
the release image and a one-off test service. The [Dockerfile](../devops/Dockerfile)
builds the same release binary for both targets. The test image also compiles
the debug suite and checks documentation, a disposable pair and the Rust
tests at runtime. Neither service starts a persistent storage role.

To reproduce the two stages on a Linux host with Docker Compose, run the
following from the repository root. The local image stays on this host.

```sh
export REGISTRY_URL=localhost
docker compose -f devops/docker-compose.swarm.yml build pulsarfs test
docker compose -f devops/docker-compose.swarm.yml run --rm test
```

PulsarCD supplies its own registry address. Check the commit in each action
log. An error resolving `HEAD` before checkout means that the build host's
working copy needs attention. Preserve any local state and initialize a clean
checkout of the default branch before retrying. Keep existing tags immutable.

## Select a test suite

| Change | Command |
| --- | --- |
| File operations and protocol | `cargo test --locked --bin pulsarfs` |
| Fixed-role processes and CLI | `cargo test --locked --test cluster` |
| Elections, partitions and degraded writes | `cargo test --locked --test failover` |
| Pools, evacuation and reserves | `cargo test --locked --test pool` |
| Rules for the composition of a pool | `cargo test --locked --bin pulsarfs tests::seats::` |
| Replacement of a host and managed routes | `cargo test --locked --test replace` |
| Replacement of a disk, transfers and diagnosis | `cargo test --locked --test rebuild` |
| Instances, assignment of roles and routes | `cargo test --locked --test instance` |
| Standby registration, admission and bytes transferred | `cargo test --locked --test standby -- --nocapture` |
| Journal checkpoints | `cargo test --locked --bin pulsarfs tests::checkpoint::` |
| FUSE clients during promotion | `cargo test --locked --bin pulsarfs tests::mount::ha::` |
| Installation script, upgrade and rollback | `cargo test --locked --test deploy` |
| Docker driver without a daemon | `cargo test --locked --bin pulsarfs docker::tests::` |
| Docker volume discovery, quotas, permissions, client launcher and SSH cleanup | `cargo test --locked --test cluster docker_` |
| Docker quota and permission changes with a lost reply and primary failover | `cargo test --locked --test failover docker_` |

List test names with `cargo test --locked -- --list`. When filtering by name,
check that at least one test ran. To see the output from one process test, run

```sh
cargo test --locked --test cluster primary_serves_confirmed_data_until_the_replica_returns -- --exact --nocapture
```

The standby suite sends an 8 MiB file through a pair, changes four bytes
and measures elapsed time and bytes sent from the survivor through a
Unix socket proxy from `replace` to `copies=2`. The proxy simulates
4 MiB/s for bulk writes of at least 1 KiB. It checks cold, preloaded
and compacted histories and reads the file again after promotion. Times
depend on local storage and heartbeat scheduling. Only the traffic and
data checks are assertions. Run one instance at a time on a 64 MiB tmpfs.

## What the Rust suites cover

The Rust tests include concurrent access, a missing acknowledgment, reads
during a replica outage, and a restart of the two services.
They also send raw FUSE messages to two mounts of the same volume.
`cargo test --locked two_mounts_follow_promotion` interrupts a numbered append after
replication, removes the primary's socket forward, checks both open handles
and mounts a third client. It exercises strict mode, a two-change degraded
allowance and recovery with both copies.
`cargo test --locked the_holder_is_excluded` takes a `flock` and a POSIX lock in two
tests. It replaces the primary, cuts off the holder, excludes it and
lets it return. The Docker tests in `src/docker/tests.rs` restart a
driver, the primary and a node while a container uses an empty volume. They use a real
primary and replica without a Docker daemon. They also check volume selection,
replacement under the same name, cleanup after a change of selection and
the driver's quota counters and permissions. Simulated replacement and
deletion during discovery check that no partial JSON report escapes.
The Docker tests in `tests/cluster.rs` check local and remote discovery,
resizing, changing the directory owner, group and mode in one record,
per-volume and shared quotas, saved inode numbers across a restart,
refusal of replacements and tunnel cleanup. They use a real storage pair
with simulated SSH, sudo, FUSE driver and Docker commands. The failover
tests stop the primary after replication, check the limits or permissions on
the promoted copy and verify that repeating the change adds no journal record.

The other tests include hard links, symbolic links, path traversal limits, sparse
files, limits per volume, owners and permissions, quota reclamation, journal corruption, interrupted compaction,
recovery from the oldest verifiable backup and refusal of older backups.
One test fills a volume with 128 MiB and 5,000 files, writes to a second one,
and checks both after compaction, a restart and a transfer to a new replica.
It also verifies that both working directories remain empty after these reads.
It needs about 1 GiB in `TMPDIR` and takes one to two minutes on a slow disk.

The [host replacement](replace-host.md) tests in `tests/replace.rs` need
Python 3, GNU coreutils and flock. They run the deployment script and real
nodes with simulated SSH, systemd and host inventory. They exercise both
lost slots, two simultaneous requests, disk checks, an interrupted target,
a returning old voter and promotion of the new one. They also prepare a
reserve twice and replace the preparing host after losing its preload
tunnel. The promoted reserve then prepares, checks and retires a spare,
preloads a new one and replaces its peer. The test repeats the command
and reads the data after the second replacement becomes primary.
Use isolated hosts to verify real SSH and user services.

The tests in `tests/rebuild.rs` replace the disk of each copy, as primary and as
replica, after a compaction with a limited history. They compare contents, links,
permissions, limits, locks and journals, and then use only the new copy. They stop
the transfer at each step and on both sides, damage the partial file, fill the target,
offer old, foreign and unauthorized disks, and compare a divergent branch. They use up to
30 MiB in `TMPDIR` for each test.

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
restart it, offer the outdated copy to the witness, stop the witness, and
reach each limit. The tests that stop a process at an exact
step need a debug build. In release builds, Cargo omits them. These tests use
`/dev/shm` if it exists. Set `TMPDIR` to run them on a disk.

The tests in `tests/pool.rs` run three to six hosts. A client writes numbered lines
all the time, and another one checks that no role is held twice. They stop and
evacuate the holder of each role, isolate the voters from a majority of reserves,
exchange the arbiter and a copy, interrupt each step of a replacement, and let old and
divergent holders return. Run them with `-- --nocapture` to see two separate durations:
the interruption of writes, and the time until redundancy is restored.
`mounts_follow_all_roles_of_a_pool` keeps files open on two mounts while each host
leaves the pool once. In `tests/instance.rs`, instances with `recovery=automatic` lose each machine,
evacuate one, and get hosts back that have lost their directory.

## Test with real FUSE mounts

After the release build, run

```sh
sh tests/fuse.sh target/release/pulsarfs
```

The script uses two temporary mounts. It checks lock conflicts,
shared access, independent ranges, blocking calls, interrupted waiters,
holder exit and recovery after a broken connection. It checks the limits and `df` of
two volumes. It fills the root volume,
deletes the file while the other mount has it open and uses the space again. One cycle
restarts the primary and waits about one minute. The command requires FUSE,
Python 3 and `fallocate` from util-linux. The test also
checks `SEEK_DATA` and `SEEK_HOLE` on a mount. Run it as root to also check
that Linux refuses access to other users on both mounts.

## Test on a Docker Swarm

Use an isolated [test Swarm](docker-swarm.md). The script creates and removes
services and a volume.

To test a Swarm with the driver on the manager and both test nodes, run
`sh tests/swarm.sh machine-a machine-b` on the manager.
The test runs a service as UID and GID 1000 without capabilities. It creates a
file with mode `0600` on the first node and checks directory permissions, usage and limits through
`docker volume inspect`. Then the test moves the service to the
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

## Test an installation

`tests/deploy.rs` runs [`pulsarfs-node`](deployment.md) below a temporary directory with simulated system commands. It needs
`ssh-keygen`, but neither root nor systemd.

`tests/deployment.sh` checks a real installation. Use an isolated Swarm of virtual machines that you can lose: it kills
processes and restarts all machines. Install the cluster `prod` with the default paths, keep the directory `site` in `/root`, and
copy `examples/service.yml` to `/root` on the first manager. For `upgrade`, put another
version on all machines as `/root/pulsarfs-new`. Then write an executable that runs a command on a machine as root,
for example `connect`:

```sh
#!/bin/sh
node=$1
shift
exec ssh -n "root@$node" "$@"
```

```sh
for step in install move crash refuse rolling together upgrade secrets clean; do
    sh tests/deployment.sh ./connect "$step" m1 m2 m3 w1 || break
done
```

The steps write lines with acknowledgment and check at the end of each step that none is missing. A restart
of all machines takes a few minutes.
