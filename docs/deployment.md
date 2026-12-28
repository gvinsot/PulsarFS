# Install on a Docker Swarm

[Documentation](README.md) / [Project](../README.md)

[`pulsarfs-node`](../deploy/pulsarfs-node) installs [one instance](cluster.md) on each machine, with systemd
services for the storage, the SSH connections and the Docker driver. Run the same commands on managers
and workers. The machines agree on the roles themselves. Every command can be repeated.

```text
Docker ── pulsarfs-docker ── pulsarfs-instance ── pulsarfs-tunnel@m2 ══ SSH ══ m2
            (root, FUSE)       (user pulsarfs)     (one for each other machine)
```

## Before you start

Each machine needs Linux with systemd, OpenSSH (client and server, with an Ed25519 host key) and a local disk.
All machines need the same processor architecture as the executable and SSH access to all others.
Machines with containers also need `/dev/fuse` and Docker Engine as root,
[without user namespace remapping](docker-swarm.md#start-the-driver-on-each-node). `pulsarfs-node check` lists
everything that is missing. It changes nothing and does not contact other machines.

Three machines get a role. [Automatic recovery](pool.md) needs a fourth one that may store data to
replace each of them. A Swarm with three managers works, and so do workers with a role.

## Describe the cluster

Copy [the example files](../examples/deployment) to a directory, here `site`:

| File | Contents |
| --- | --- |
| `site.conf` | Name of the cluster. Optional: `DIR` for the data, `MOUNT` for the driver, and `DOCKER=no` |
| `hosts` | [The machines and what each may do](cluster.md#list-the-machines). Keep the line `recovery=automatic`. |
| `peers` | Address and public keys of each machine |

Use the names from `docker node ls`. Mark no fixed roles: `roles` only says what a machine **may** do.
These are three separate decisions:

| Decision | Where |
| --- | --- |
| Run the service | `pulsarfs-node install` |
| Use the disk of a machine | `roles=data` in `hosts` |
| Hold a copy or the vote of the arbiter now | The primary decides, [with the agreement of the voters](pool.md#how-a-role-moves) |

## Install

1. Build the executable once, with [the same or an older C library](getting-started.md#build-the-binary) than the machines have.
   Copy it, `pulsarfs-node` and `site` to each machine, for example to `/root`.
2. On each machine, print its line for `peers`. This creates its secret key, which never leaves it:

   ```sh
   ./pulsarfs-node keys m1 10.0.0.1
   ```

3. Put all lines into `site/peers`. Transfer them in a way that you trust, because the machines
   accept each other by these keys. Copy the complete directory `site` to all machines.
4. On each machine, in any order:

   ```sh
   ./pulsarfs-node check site m1
   ./pulsarfs-node install site m1 ./pulsarfs
   pulsarfs-node status
   ```

As soon as three machines can hold the roles, `status` shows `state=ready`. The driver starts by itself.
Within a minute, the nodes get the label `pulsarfs=CLUSTER`. Then deploy
[the example service](../examples/service.yml):

```sh
docker stack deploy -c examples/service.yml app
```

Run `install` again after each change of `site`. It restarts only the connections
that have changed. It never restarts the storage or the driver, and tells you if they need it.

## What runs

| Service | Account | Purpose |
| --- | --- | --- |
| `pulsarfs-instance` | `pulsarfs` | Storage, votes and routes |
| `pulsarfs-tunnel@HOST` | `pulsarfs` | SSH connection to one other machine |
| `pulsarfs-docker` | `root` | FUSE mount and volume driver |
| `pulsarfs-label.timer` | `root` | Shows the driver to Docker. On managers, updates the labels. |

systemd restarts each of them after a failure.

- **Start.** The storage and the connections do not need Docker or a network that is already complete, so three managers can start
  together. Docker waits for the driver up to 90 seconds, and starts without it if there is no primary.
  The driver then continues to try. Until it has a mount of the right cluster, its socket does not exist and Docker
  refuses the volume. No local directory takes its place.
- **Stop.** Docker stops its containers first, then the driver unmounts, then the storage stops.
- **After a crash.** The new driver removes the dead mount and the socket of the old one, but only if both belong to PulsarFS and
  root, and nobody serves them. It refuses anything else. If the mount disappears, the driver ends and starts again.
- **Containers that were running** during a crash of the driver keep a dead mount. Only a new container can
  use the volume. The health check in the example makes Swarm replace it.

Each manager checks every 15 seconds which nodes [have registered](docker-swarm.md#volumes-in-use) a working driver with the
primary of this cluster. It gives them the label, and takes it away after about a minute without a driver. Swarm
then moves the services that require the label. It does not touch a label with another value, or nodes with the same name.
Without a primary, no label changes.

## Security

- Each machine has its own SSH key in `/etc/pulsarfs/ssh`, which only the account `pulsarfs` can read. The key opens one
  thing on the other machines: the socket `/run/pulsarfs/gate/cluster.sock`. It allows no shell, no TCP forward and no other socket.
- Connections arrive in the separate account `pulsarfs-ssh`, which cannot read the data. The instance
  then [checks the identity](cluster.md#what-each-machine-may-do) of each machine again.
- Host keys come from `peers` only. An unknown or changed one is refused.
- `site` contains no secrets, and `pulsarfs-node` refuses a private key in it. Do not copy `/etc/pulsarfs/ssh` or the data directory
  into images or repositories. Encrypt backups of the data directory: it contains the identity of the machine.
- To replace a key, delete `/etc/pulsarfs/ssh/id_ed25519`, run `keys` again, and update `peers` on all machines.

If your `sshd_config` has `AllowUsers`, add `pulsarfs-ssh`.

## Add or maintain a machine

**Add a machine:** add its line to `hosts` and `peers`, and run `install` on all machines. With `roles=data` it is a reserve:
it has no vote until the primary needs it. You can prepare it long before. No other machine has to be online for
`check` and `install`. Stacks do not change.

**Maintenance:** move the containers and the roles away. Run the second command on a machine with `roles=data`:

```sh
docker node update --availability drain m2
pulsarfs evacuate /var/lib/pulsarfs/instance/submit.sock m2
pulsarfs-node status   # Wait for role=evacuated in the line of m2
```

Afterwards, use `pulsarfs readmit` and `--availability active`. For a short restart, only drain the node:
its copy receives the missing changes when it returns.

**Lost disk:** `install` refuses to continue if the data directory has lost its identity, because the disk may just
not be mounted. If it is really lost, delete `/etc/pulsarfs/node.conf` and install again. The machine becomes an empty reserve.

**Remove a machine:** evacuate it, run `pulsarfs-node uninstall` there, and remove its lines on all others. Its files stay on its disk.

For a cluster [without automatic recovery](cluster.md), leave out the line `recovery`. The same installation then serves as the target for
the [manual replacement](cluster.md#replace-a-lost-machine) or as [a prepared reserve](cluster.md#prepare-a-reserve).

## Upgrade

Versions with different [socket protocols](storage.md#upgrade-an-existing-volume) do not talk to each other. So plan
an interruption, and use the same version everywhere.

1. Run `./pulsarfs-node install site HOST ./pulsarfs` with the new files on **all** machines. The new version waits next to the old one,
   which continues to run.
2. Stop the services that use volumes, for example with `docker service scale app_counter=0`.
3. Run `pulsarfs-node stop` on all machines. They stay stopped, also if one restarts now.
4. Run `pulsarfs-node backup` on all machines. It prints the new directory. The files are complete only with the backups of all machines.
5. Run `pulsarfs-node start` on all machines, wait for `state=ready`, and start the services.

**After an interruption, repeat the current step.** Each machine has either the old or the new version, never a mix.
As long as versions differ, their machines cannot form a majority together. Changes that were confirmed before stay on both copies.

## Go back to the previous version

Run `pulsarfs-node stop` on all machines, then `pulsarfs-node rollback` on all. It selects the old version only if this version can
read every change in the copies of this machine. If all machines agree, run `pulsarfs-node start` on all.
All changes since the upgrade remain.

If a machine refuses, the new version has written [a format](storage.md#upgrade-an-existing-volume) that the old one cannot read. Then choose:

- **Nothing was written since the backup:** run `pulsarfs-node rollback BACKUP` on all machines, with the directory from step 4.
  It compares both journals and refuses if a single confirmed change of a file is missing in the backup. If no machine refuses, `start`
  restores the directory. The replaced one stays in `instance.kept-TIME`.
- **There are new changes:** do not use the backup. Run `pulsarfs-node start` to continue with the new version, or copy the
  files to a new cluster of the old version [as below](#move-from-fixed-roles).

Do the same on all machines before the first `start`. Do not mix restored and current directories: their votes belong together.
To cancel before `start`, run `install` with the version that `status` shows as `current`.

## Move from fixed roles

A [pair with fixed roles](two-hosts.md) or [with a witness](high-availability.md) cannot become an instance:
its directories contain no identities. Copy the files to a new cluster. The old one stays unchanged, so you can return to it.

1. Install the new cluster next to the old one, with `DOCKER=no` in `site.conf` because the name of the driver is still in use.
   `DIR` and `MOUNT` must be new directories.
2. Write down the limits of each volume, then stop all services that use volumes:

   ```sh
   pulsarfs quota "$old_api" /.pulsarfs-docker/app_files
   ```

3. On a machine that reaches both clusters, mount both, as root:

   ```sh
   new_api=/var/lib/pulsarfs/instance/submit.sock
   mkdir -p /mnt/old /mnt/new
   pulsarfs mount --ha old "$old_a" "$old_b" /mnt/old &
   pulsarfs mount --pool prod /var/lib/pulsarfs/instance/pool /mnt/new &
   ```

4. For each volume, create the new one with its limits, copy, and compare. `mkdir` fails if a driver has already created the directory:

   ```sh
   volume=/.pulsarfs-docker/app_files
   pulsarfs mkdir "$new_api" /.pulsarfs-docker
   pulsarfs chmod "$new_api" /.pulsarfs-docker 700
   pulsarfs volume "$new_api" "$volume" 256M 10000
   cp -a "/mnt/old$volume/." "/mnt/new$volume/"
   sync -f "/mnt/new$volume"
   diff -r --no-dereference "/mnt/old$volume" "/mnt/new$volume" && echo equal
   ```

5. Unmount both. Stop the old driver on all machines, and disable its automatic start. Set `DOCKER=yes`, run `install` on all machines, and start the services.
   Their stacks do not change, except for the constraint `node.labels.pulsarfs`.

**To go back**, stop the services, set `DOCKER=no`, run `install`, and start the old driver again. If services have
already written to the new cluster, first copy the volumes back in the same way. Keep the old directories
until you no longer need this.
