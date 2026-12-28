# PulsarFS

PulsarFS is an experimental Linux file system written in Rust. Applications
on two computers can read and write the same directory tree through
[FUSE](https://docs.rs/fuser/0.23.0/fuser/trait.Filesystem.html) or
[Docker Swarm volumes](docs/docker-swarm.md). A single primary orders
changes. By default, both disks store each change before the client gets
a successful reply.

> **Use test data only.** Keep Unix sockets private. Anyone with API access
> controls the tree. If one disk goes offline, writes normally stop.
> [Degraded mode](docs/ha-recovery.md#continue-with-one-copy) puts new
> writes at risk until the second copy catches up.

## Try it locally

You need Linux, stable Rust 1.89 or later, Cargo and a C compiler.
Run the smoke test from the repository root.

```sh
sh scripts/smoke.sh
```

This builds the debug binary, starts a temporary replica and primary,
writes and synchronizes a file, then reads it back. Look for
`PulsarFS smoke test passed`. The script stops both services and removes
the temporary data. It works without FUSE, Docker or root privileges.

To keep the services running and try two mounts, follow the
[local walkthrough](docs/getting-started.md).

## Choose a setup

| Goal | Start here |
| --- | --- |
| Use a Docker volume on one or two Linux hosts | [Créer un volume Docker](docs/docker-local.md) et [le partager avec une seconde machine](docs/docker-local.md#partager-le-volume-avec-une-seconde-machine) (français) |
| Share a tree over SSH with fixed roles | [Two computers](docs/two-hosts.md) and [outage behavior](docs/replication.md) |
| Let either copy take over | [Automatic promotion with a witness](docs/high-availability.md) |
| Serve many machines and assign the roles automatically | [One instance per machine](docs/cluster.md) |
| Replace lost hosts automatically | [Automatic recovery with reserves](docs/pool.md) |
| Install a whole Docker Swarm with systemd | [Deployment](docs/deployment.md) |
| Use named volumes in a stack | [Docker driver](docs/docker-swarm.md) and [example stack](examples/swarm.yml) |
| Work on PulsarFS | [Testing](docs/testing.md) and [agent guide](AGENTS.md) |

See the [documentation index](docs/README.md) for file operations, quotas,
locks, recovery, storage limits and compatibility.
