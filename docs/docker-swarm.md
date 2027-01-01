# Docker Swarm volumes

[Documentation](README.md) / [Project](../README.md)

Without Swarm, see [Créer un volume Docker](docker-local.md) and
[connect a second host](docker-local.md#partager-le-volume-avec-une-seconde-machine) (in French).

Run shell commands from the repository root. Start with the
[release build](getting-started.md#build-the-binary) and a working FUSE device.

The `pulsarfs` [Docker volume driver](https://docs.docker.com/engine/extend/plugins_volume/)
runs on each Linux host. It mounts PulsarFS once and gives Docker a separate
directory for each named volume. The driver reports `global` scope.
A task that moves to another node can read the same files there.

For elected roles, [start the driver with both API sockets](high-availability.md#follow-the-primary-from-a-mount-or-docker)
on each eligible node, or [the routes of the local instance](cluster.md#start-an-instance). The driver follows promotions without remounting.
It can attach an existing named volume during a read-only outage. A missing
namespace or volume then requires a write and is refused. The same applies to
a driver that started during the outage and could not
[register its node](#volumes-in-use) yet. The driver checks
the mounted directory against the primary before returning a bind path.
If its mount is detached or replaced, the driver ends with an error and must start again.
With [automatic recovery](pool.md#connect-clients), start it with `--pool` instead. Stacks and
volumes stay the same when roles move to other hosts.
For fixed roles, use the single-socket setup below.
Each named volume has [its own limits](files.md#volume-limits), which its containers
see in `df`.

## Start the driver on each node

To run it as a service on all machines, use [the installation script](deployment.md). To start it yourself:

Use a test Swarm with rootful Docker Engine and no user namespace remapping.
The driver must run as root. Containers can use any
[UID and GID](files.md#owners-and-permissions).
The containers do not need privileged mode, a Docker socket, or a FUSE device.

1. Start the storage services and SSH tunnel as in
   [Test on two computers](two-hosts.md#test-on-two-computers).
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
tunnel are ready and before Docker starts the containers. With `NOTIFY_SOCKET`, it tells
systemd when it is ready (`Type=notify`).

### Attach existing volumes on a client

The [local launcher](docker-local.md#rattacher-plusieurs-volumes-avec-un-seul-tunnel)
uses `--attach NAME=INO ...` on the second host. To see the names and inode
numbers available on A, run the following on B with the forwarded socket
in `$api`. This read-only command also accepts the same `--ha` and `--pool`
arguments as the driver. It needs no mount and lists all Docker volumes
on the storage pair, including those outside a running driver's selection.

```sh
target/release/pulsarfs docker-volumes "$api"
```

Each line has the form `NAME=INO`. To select one existing volume, for
example `notes`, stop the driver on B and run

```sh
binding=$(target/release/pulsarfs docker-volumes "$api" notes) &&
sudo target/release/pulsarfs docker "$api" /srv/pulsarfs --attach "$binding"
```

To check a saved selection on the same pair, pass the saved `NAME=INO`
arguments to `docker-volumes`. It checks every name before printing the
bindings in the supplied order. A missing, duplicate or replaced volume
fails the command. Inode numbers can coincide on different pairs.

The driver checks every name and inode before opening the plugin socket.
Docker can list and mount only the selected volumes. A create request can reuse
one, but cannot create a missing directory. Removal is disabled. Containers
can still write files. If a volume is replaced, verify the replacement and
restart with its new inode. This selection applies to Docker requests only.
Keep the API socket and host mount private.

## Deploy the example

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

[The example](../examples/swarm.yml) starts one writer on each labeled node.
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
```

The driver returns an error if you request different limits for a volume that
already exists. Use [docker-limit](#change-volume-limits) to resize it.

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
Use [docker-access](#change-volume-permissions) to change all three values
on an existing volume. Root in a container without `cap_drop` can bypass the
permissions in its volumes, as with local volumes.

Volumes from earlier versions keep their files but continue to share the
limits of the root volume. You can increase these with `pulsarfs limit "$api" /`.
To give such a volume its own limits, create a new one and copy the files.

## Check volume usage

On a host running the driver, inspect a volume known to Docker. The
[driver's Get response](https://docs.docker.com/engine/extend/plugins_volume/#volumedriverget)
includes the directory inode, permissions and current quota counters in `Status`.

```sh
docker volume inspect --format '{{json .Status}}' notes
```

With direct access to the primary socket in `$api`, you can read the same
fields without Docker or a mount. The first command lists all Docker
volumes in the tree. The second reads only the named volumes, in order.

```sh
target/release/pulsarfs docker-volumes "$api" --json
target/release/pulsarfs docker-volumes "$api" --json notes media
```

Each object in the JSON array includes `name` and the following fields.

| Field | Meaning |
| --- | --- |
| `ino` | Directory inode for [attachment](#attach-existing-volumes-on-a-client) |
| `uid`, `gid` | Numeric owner and group of the directory, both `null` if [no owner is recorded](files.md#owners-and-permissions) |
| `mode` | Directory permissions as a four-digit octal string, for example `"0750"` |
| `quota_root` | Inode of the directory whose limits apply |
| `shared_quota` | True when the directory inherits another directory's limits |
| `bytes`, `max_bytes` | Logical bytes in use and their limit |
| `inodes`, `max_inodes` | Inodes in use and their limit, including the quota root |

Count each `quota_root` only once. An older volume can include usage
outside the Docker namespace. Monitor free space on the disks separately.
The command reads directory attributes and quotas separately. Values may
change between reads. You can supply saved `NAME=INO` bindings to verify them
first. A failed lookup or quota read leaves standard output empty. An
empty inventory returns `[]`.

## Change volume permissions

Changing the directory owner, group or mode can grant or revoke access on
every host using the volume. Check the service's numeric UID and GID, the
storage pair and the current directory inode first. Inode numbers can
coincide on different pairs. Use the primary socket in `$api`.

```sh
target/release/pulsarfs docker-volumes "$api" --json app
```

For example, to give UID 1000 write access and GID 1001 read and search
access, replace `3` below with the verified inode and run

```sh
target/release/pulsarfs docker-access "$api" app=3 1000:1001 0750
target/release/pulsarfs docker-volumes "$api" --json app=3
```

Both commands accept the driver's `--ha` and `--pool` arguments in place
of `"$api"`. The mode is octal, up to `7777`. The command verifies the
directory without following symbolic links and sets all three values in
one change. It leaves existing files, subdirectories and quotas untouched.
Open files stay open.

`docker-access` is silent on success. If the reply is lost, check `uid`,
`gid` and `mode` on the current primary for the same `NAME=INO` before
retrying. Matching values require no journal entry.

## Change volume limits

You can change both limits while containers are running. Lowering a limit
can block future writes. First [check usage](#check-volume-usage) and verify
the storage pair and volume inode. Inode numbers can coincide on different
pairs. For the `media` volume above, use the primary socket in `$api`.

```sh
target/release/pulsarfs docker-volumes "$api" --json media
```

If the report shows `"ino":3` and `"shared_quota":false`, the following
commands set limits of 20 GiB and 200,000 inodes and read them back.
Replace `3` in both commands with the inode you verified.

```sh
target/release/pulsarfs docker-limit "$api" media=3 20G 200000
target/release/pulsarfs docker-volumes "$api" --json media=3
```

Both commands also accept the driver's `--ha` or `--pool` arguments in
place of `"$api"`. The change targets only the verified inode. A missing
or replaced volume, a symbolic link, a shared quota or
[limits below current usage](files.md#volume-limits) cause an error.
Keep any explicit `size` and `inodes` in the stack's `driver_opts` in sync
with the new limits before redeploying.

`docker-limit` is silent on success. If the reply is lost, check
`max_bytes` and `max_inodes` on the current primary with the same
`NAME=INO` before retrying. Matching limits require no journal entry.

## Stop the example

Run `docker stack rm lab` on the manager. The volume and its files remain.
The driver reserves `/.pulsarfs-docker/<volume-name>` in the shared tree.
Use unique names for unrelated services.

The driver refuses to remove a nonempty directory. After you empty a test
volume, you can run `docker volume rm` with its name on one node. This fails
while a container on any node [uses the volume](#volumes-in-use).

Stop the driver with Ctrl+C or SIGTERM after all its containers stop.
It removes the socket and unmounts the file system.
If the driver crashes, start it again. It removes the dead mount and the
socket of the old process, if both belong to PulsarFS and the same user and
nobody serves them. The containers that used the old mount must also start again,
for example with [a health check](../examples/service.yml).

## Volumes in use

Both copies record which containers of each node use a volume. Mounting and
unmounting are safe to repeat. The primary refuses to remove or rename a volume, with
`EBUSY`, in these cases. The error message of the driver names the nodes.

- A container on any node still uses the volume, also if its driver has stopped.
- **The use cannot be verified.** After a promotion or a restart of the
  primary, each registered node must first report its containers. The drivers do
  this every 10 seconds. A stopped or lost node therefore delays the removal of
  *all* volumes until it returns or you [exclude it](locks.md#exclude-a-lost-client).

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
