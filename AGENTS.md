# Working on PulsarFS

PulsarFS is a single Linux Rust binary. Start in the repository root.
Use the [documentation index](docs/README.md) to load only the guide for
the behavior you are changing.

## Repeated tasks

| Task | Repository skill | First command |
| --- | --- | --- |
| Run a disposable pair | [pulsarfs-run](.agents/skills/pulsarfs-run/SKILL.md) | `sh scripts/smoke.sh` |
| Select tests and verify a change | [pulsarfs-test](.agents/skills/pulsarfs-test/SKILL.md) | `cargo test --locked -- --list` |
| Update guides and examples | [pulsarfs-docs](.agents/skills/pulsarfs-docs/SKILL.md) | `python3 scripts/check-docs.py` |

## Source map

| Concern | Start in | Exercise with |
| --- | --- | --- |
| CLI, request processing and fixed roles | `src/main.rs`, `src/service.rs` | `tests/cluster.rs` |
| Files, paths, blocks, quotas and rollback | `src/fs.rs`, `src/fs/` | `src/tests/volumes.rs`, `src/tests/links.rs`, `src/tests/owners.rs` |
| Replay, durability and compaction | `src/journal.rs`, `src/journal/checkpoint.rs` | `src/tests/checkpoint.rs`, `src/tests/outage.rs` |
| Elections, votes and proofs | `src/node.rs`, `src/mandate.rs` | `src/tests/mandate.rs`, `tests/failover.rs` |
| Automatic recovery: composition, choice of reserves, changes of seats | `src/pool.rs`, `src/mandate/seats.rs`, `src/node/reorganize.rs`, `src/host.rs` | `src/tests/seats.rs`, `tests/pool.rs` |
| Instances, their identity and rights, first assignment of roles, routes, cluster state | `src/cluster.rs`, `src/cluster/` | `src/cluster/tests.rs`, `tests/instance.rs` |
| Transfers to a new or outdated copy, history diagnosis | `src/rebuild.rs`, `src/journal/diagnosis.rs` | `tests/rebuild.rs` |
| Socket protocol and HA discovery | `src/rpc.rs` | `src/rpc/tests.rs`, `src/tests/mount/ha.rs` |
| Mounts, open inodes and locks | `src/mount.rs`, `src/mount/locking.rs`, `src/lease.rs`, `src/locks.rs` | `src/tests/mount.rs`, `src/tests/lease.rs`, `src/tests/locks.rs` |
| Docker volume lifecycle, stale mounts | `src/docker.rs`, `src/docker/` | `src/docker/tests.rs`, `tests/swarm.sh` |
| Installation, systemd services, upgrade and rollback | `deploy/pulsarfs-node` | `tests/deploy.rs`, `tests/deployment.sh` |

## Checks that matter here

- Use `--locked` for routine Cargo builds and tests. The debug test profile
  includes failpoints omitted from release builds. See [local checks](docs/testing.md#local-checks).
- Exercise both sides of any change to the wire format or durable records.
  Check replay of older state, incompatible peers and the
  [upgrade guide](docs/storage.md#upgrade-an-existing-volume).
- A lost reply can hide a committed change. Test the confirmed state after
  reconnecting before repeating a mutation. Keep strict and degraded write
  guarantees distinct in tests.
- Use fresh private directories for experiments. Socket access grants full
  control. Keep real journals, ballots, proofs and Docker state intact.
