# PulsarFS documentation

[Project home](../README.md)

Start with [a local pair](getting-started.md) to create and synchronize a
file. Follow the [request path](architecture.md) to see how two mounts share
one tree. Run shell examples from the repository root unless a step names
a different host or directory.

## Set up a lab

| Environment | Guide |
| --- | --- |
| One Linux machine | [Build, try the CLI, mount twice and stop](getting-started.md) |
| One Docker host | [Créer un volume Docker en deux étapes (français)](docker-local.md) |
| Two Docker hosts, storage on the first | [Partager le volume avec une seconde machine (français)](docker-local.md#partager-le-volume-avec-une-seconde-machine) |
| Two machines, fixed primary | [Forward private sockets over SSH](two-hosts.md) |
| Two copies and a witness | [Elect a primary and configure HA clients](high-availability.md) |
| Any number of machines | [Run one instance per machine and assign the roles](cluster.md) |
| Any number of machines, roles that move | [Replace lost hosts automatically](pool.md) |
| Swarm with systemd | [Install all machines with one script](deployment.md) |
| Test Swarm | [Install the driver and run the example stack](docker-swarm.md) |

## Use the file system

- [Volumes and quotas](files.md#volume-limits) default to 64 MiB of logical
  data and 4,096 inodes per volume, including its directory.
- [Owners and permissions](files.md#owners-and-permissions) explains numeric
  user IDs, mount access and the API trust boundary.
- Try [hard links](files.md#hard-links), [symbolic links](files.md#symbolic-links)
  and [sparse files](files.md#sparse-files) in the CLI.
- [Advisory locks](locks.md) covers lock conflicts and session lifetime.

## Diagnose and maintain a pair

| Situation | Where to look |
| --- | --- |
| The cluster has no roles, or a machine is missing | [Read the cluster state](cluster.md#monitor-the-cluster) |
| You need to identify a Docker volume before reconnecting | [List volumes locally or over SSH](docker-local.md#lister-les-volumes-et-vérifier-leur-identité) (français) or [check saved inode numbers](docker-swarm.md#attach-existing-volumes-on-a-client) |
| A container cannot write to a Docker volume | [Check and change directory permissions](docker-swarm.md#change-volume-permissions) or [modifier les droits du volume](docker-local.md#modifier-les-droits-du-volume) (français) |
| A Docker volume is running out of space | [Check usage](docker-swarm.md#check-volume-usage) and [change the limits](docker-swarm.md#change-volume-limits) or [consulter](docker-local.md#consulter-les-quotas) et [modifier les quotas à distance](docker-local.md#modifier-les-quotas) (français) |
| A write failed or its reply was lost | [Fixed roles](replication.md#if-the-computers-cannot-communicate) or [HA clients](high-availability.md#follow-the-primary-from-a-mount-or-docker) |
| A voter stopped or the primary is read-only | [Interpret status](high-availability.md#what-each-copy-can-do) and [recover an elected pair](ha-recovery.md#after-a-failure) |
| A storage host is lost | [Replace it from the survivor](replace-host.md) |
| Keep spare capacity for either data slot | [Prepare an SSH host](replace-host.md#prepare-a-standby) or [manage private forwards](ha-recovery.md#keep-a-standby-for-either-copy) |
| The disk of a copy is lost or damaged | [Rebuild it from the other copy](ha-recovery.md#replace-a-lost-disk) |
| A host is lost or needs maintenance, with automatic recovery | [Roles that move](pool.md#what-happens-after-a-failure) and [evacuation](pool.md#evacuate-a-host) |
| The primary shows `divergent` | [Compare both histories](ha-recovery.md#examine-a-different-history) |
| A mount or Docker node disappeared | [Inspect sessions](locks.md#exclude-a-lost-client) and [volumes in use](docker-swarm.md#volumes-in-use) |
| A deletion did not free space | [Logical quota](storage.md#reclaim-deleted-files) and [disk usage](storage.md#compact-the-journals) |
| A replica needs to catch up | [Journal replay](replication.md#when-the-services-start-again) and [retained history](storage.md#limit-the-digest-history) |
| Upgrade an installed cluster, or go back | [Procedure and interruptions](deployment.md#upgrade) |
| Plan an upgrade or a move | [Format compatibility](storage.md#upgrade-an-existing-volume) and [offline voter migration](ha-recovery.md#move-a-voter-to-another-host) |

## Develop and verify

- [Architecture and limits](architecture.md) describes memory use, disk
  requirements and Linux compatibility.
- [Testing](testing.md) separates local checks from real FUSE and Swarm tests.
- [Agent guide](../AGENTS.md) maps the Rust modules to tests and reusable skills.
