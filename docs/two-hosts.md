# Test on two computers

[Documentation](README.md) / [Project](../README.md)

To keep both copies on A and use an existing Docker volume on B, follow
[the Docker client instructions](docker-local.md#partager-le-volume-avec-une-seconde-machine) (in French).
The procedure below stores one copy on each computer.

Follow the [build and FUSE prerequisites](getting-started.md) on Linux.
Put the same `pulsarfs` executable on the PATH of both computers. This example
uses [fixed roles](replication.md). For elections, see [Automatic promotion](high-availability.md#automatic-promotion).
In this example, user `alice` has an account on each computer and SSH access
from A to B. The account must have the same UID and GID on both computers
(`id alice`), because PulsarFS [compares only numbers](files.md#owners-and-permissions).
Change the absolute paths as necessary.

On **each computer**, create the two directories.
The first is a private directory for PulsarFS. The second is an empty mount point.

```sh
mkdir -m 700 /home/alice/pfs /home/alice/mount
```

On **B**, start the replica in the foreground.

```sh
pulsarfs replica /home/alice/pfs/volume test
```

On **A**, start the primary.
Open the SSH tunnel.
Keep the tunnel open.

[OpenSSH forwards two Unix sockets](https://man.openbsd.org/ssh).
The `-L` option sends replication data from A to B.
The `-R` option sends requests from B to A.

```sh
pulsarfs primary /home/alice/pfs/volume test /home/alice/pfs/pair.sock &
ssh -N -o ExitOnForwardFailure=yes \
  -L /home/alice/pfs/pair.sock:/home/alice/pfs/volume/replica.sock \
  -R /home/alice/pfs/api.sock:/home/alice/pfs/volume/api.sock alice@machine-b
```

Open a new terminal on each computer.
Run the applicable command on each computer.

```sh
# On A
pulsarfs mount /home/alice/pfs/volume/api.sock /home/alice/mount
# On B
pulsarfs mount /home/alice/pfs/api.sock /home/alice/mount
```

1. Create a file on mount A.
2. Append text to the file on mount B.
3. Read the file again on mount A.

To check blocking locks from the project directory on each computer,
create a test file and take an exclusive lock on A.

```sh
touch /home/alice/mount/lock-test
python3 -S tests/locks.py hold /home/alice/mount/lock-test flock
```

Once A prints `locked`, run the same Python command on B. It prints
`ready` and waits. Stop the holder on A with Ctrl+C. B should print
`locked`. Stop B and repeat with `lockf` in place of `flock` on both
computers to test POSIX locks. Remove the test file when finished.

To stop the test, run `fusermount3 -u /home/alice/mount` on each computer.
Then close the SSH tunnel.
Stop the services.
Before you restart the tunnel, make sure that the previous socket paths are available.
