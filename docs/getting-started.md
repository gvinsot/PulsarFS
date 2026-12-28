# Run PulsarFS locally

[Documentation](README.md) / [Project](../README.md)

Use Linux, Cargo, a C compiler, and a stable version of Rust (1.89 or higher).
You can run the Cargo tests and the command-line client without FUSE.
To mount the file system, you must have `/dev/fuse`.
If you are not the root user, `fusermount3` is also necessary.

For a quick check without mounts, run `sh scripts/smoke.sh` from the repository
root. It builds the debug binary and uses a disposable pair. To keep the
services running for your own commands, follow the steps below in one shell.

## Build the binary

Build PulsarFS in the project directory. Keep this shell open for the lab.

```sh
cargo build --locked --release
export PATH="$PWD/target/release:$PATH"
```

## Start the services

Start the replica in a new private directory.

```sh
lab=$(mktemp -d)
mkdir "$lab/mount-a" "$lab/mount-b"
pulsarfs replica "$lab/b" test &
replica=$!
```

When the replica announces its socket, start the primary.

```sh
pulsarfs primary "$lab/a" test "$lab/b/replica.sock" &
primary=$!
```

Wait for the primary to announce its API socket.
Each service creates a private directory for its volume.
To open the volumes again, use the same paths, pair identifier, and roles.

## Test the command-line client

These commands create a file, write `Hello` to it, and read it again.
The last two commands synchronize the volumes and show the command-line help.

```sh
api="$lab/a/api.sock"
pulsarfs create "$api" /note
pulsarfs write "$api" /note 0 Hello
pulsarfs cat "$api" /note
printf '\n'
pulsarfs sync "$api"
pulsarfs --help
```

The output should include `Hello`. Keep this shell open to try
[volumes, permissions and links](files.md) or inspect [journal history](storage.md#limit-the-digest-history).
Keep `$lab` private. Anyone who can reach the API socket controls the tree.

## Test the FUSE mounts

If you have FUSE, mount the same directory tree twice.

```sh
pulsarfs mount "$api" "$lab/mount-a" &
pulsarfs mount "$api" "$lab/mount-b" &
```

Wait until the two mounts are active.
Append text to the file on mount B.
Read the file on mount A.

```sh
mountpoint "$lab/mount-a" && mountpoint "$lab/mount-b" &&
    printf ' everyone\n' >> "$lab/mount-b/note" &&
    cat "$lab/mount-a/note"
```

The `cat` command shows `Hello everyone`. Both mounts also share [advisory locks](locks.md).

## Stop the local test

If you used FUSE, unmount the file system at each mount point.

```sh
fusermount3 -u "$lab/mount-a"
fusermount3 -u "$lab/mount-b"
```

Stop the two services. The volumes stay in `$lab`.

```sh
kill "$primary" "$replica"
```
