# Files and volumes

[Documentation](README.md) / [Project](../README.md)

Run these examples in the [local test shell](getting-started.md#test-the-command-line-client).
They use `$api` for the primary socket and `/note` for the file containing `Hello`.
Paths passed to the command-line client refer to the shared tree.

## Volume limits

A *volume* is a directory with its own limits for bytes and inodes. When one
volume is full, the others still accept data if the disks have free space.
The root directory is also a volume. It contains everything that is not in
another volume.

```sh
pulsarfs volume "$api" /media 10G 100000
pulsarfs quota "$api" /media
# bytes=0 inodes=1 max_bytes=10737418240 max_inodes=100000
pulsarfs limit "$api" /media 20G 200000
pulsarfs limit "$api" / 1G 10000      # The root volume
```

Without the two numbers, `volume` uses 64 MiB and 4,096 inodes. A size is in
bytes or ends in `K`, `M`, `G` or `T` (powers of 1,024). The maximum is 1 TiB
and 1,048,576 inodes for each volume, with up to 4,096 volumes. You can
change the limits at any time, but not to less than the current use.
You cannot turn an existing ordinary directory into a volume.

On a mount, `df` in a volume shows the limits and free space of that volume.
A limit does not reserve disk space. `df` does not show the free space of
the disks on A and B, so monitor them separately.

Files cannot move or have hard links between two volumes. As between two
file systems, `rename` and `link` return `EXDEV`, and `mv` copies the file.
A write that would make one file larger than the entire volume returns
`EFBIG`. Other changes beyond a limit return `ENOSPC`.

## Owners and permissions

Each file, directory and symbolic link has a numeric user ID (UID), group ID
(GID) and mode. Both computers store the same values. On each mount, Linux
uses them to check every access, with the usual rules for owner, group and others.
A changed mode applies to the next access on both mounts. Files that are already
open stay open, as on a local file system.

- A new file belongs to the process that creates it. In a directory with the
  set-group-ID bit, it gets the group of the directory.
- `chown`, `chmod`, and the sticky bit work as usual. PulsarFS mounts ignore the
  set-user-ID and set-group-ID bits of programs (`nosuid`).
- PulsarFS compares only numbers. Use the same UID and GID for an account
  on all computers.

If root starts `pulsarfs mount`, all users can use the mount within these
permissions. The root directory starts with mode `0700`, so grant access first.
Mounts of other users only accept their own user. To change this, enable
`user_allow_other` in `/etc/fuse.conf` and add `--allow-other`.

You can also use the command-line client. Its new files belong to the user
who runs the command.

```sh
pulsarfs volume "$api" /team
pulsarfs chown "$api" /team 1000:1000
pulsarfs chmod "$api" /team 750
pulsarfs stat "$api" /team owner    # 1000:1000
pulsarfs stat "$api" /team mode     # 750
```

The permissions apply to mounts only. **A user or computer with access to the
API socket can read and change everything**, so keep the socket private.
The root directory of the tree and inodes from earlier versions have no owner
at first. `stat` shows `none`, and each mount shows the user who started it.
The first `chown` or `chmod` on a mount, or `pulsarfs chown`, records an owner.

## Hard links

A [hard link](https://man7.org/linux/man-pages/man2/link.2.html) gives an
existing file another name. Both names refer to the same inode. A change to
the data or permissions through one name is visible through the other.

Use the file from the local test to try this feature.

```sh
pulsarfs mkdir "$api" /docs
pulsarfs ln "$api" /note /docs/alias
pulsarfs stat "$api" /note ino
pulsarfs stat "$api" /docs/alias ino    # Same inode number
pulsarfs stat "$api" /note links        # 2
pulsarfs rm "$api" /docs/alias
pulsarfs stat "$api" /note links        # 1
pulsarfs rmdir "$api" /docs
```

On Linux, use `ln` with both paths on the same mount. The new name appears
on both mounts. The destination must be a new name. You cannot create a
hard link to a directory.

A volume can hold additional file names for up to half of its inode limit,
and at least 2,048.
Each file counts only once toward the inode and data limits. Removing one
of several names frees a name slot. After you remove the last name, open
file descriptors still work. The inode counts against the quota until the
last descriptor on either mount [is closed](storage.md#reclaim-deleted-files).

## Symbolic links

A [symbolic link](https://man7.org/linux/man-pages/man7/symlink.7.html)
stores a path. Both computers store the same path, even if the target
does not exist. A relative path starts in the directory that contains the
link. For example, use the `/note` file from the local test.

```sh
pulsarfs mkdir "$api" /links
pulsarfs symlink "$api" ../note /links/current
pulsarfs readlink "$api" /links/current    # ../note
pulsarfs cat "$api" /links/current         # Hello
pulsarfs rm "$api" /links/current          # Keeps /note
pulsarfs rmdir "$api" /links
```

Use `ln -s` and `readlink` on a mount. **Use relative paths within the
shared tree if the mount points differ.** On a mount, Linux resolves an
absolute path from the root of the calling process. A link can lead outside
the mount. Only follow links from writers you trust.

The command-line client resolves paths inside the volume. An absolute
target starts at the volume root. A path can follow up to 40 links.
`stat`, `readlink`, `ln`, `mv` and `rm` act on the final link itself.
File operations such as `cat` and `write` follow the link to its target.
Each symbolic link uses one inode. Its target counts toward the logical
data limit and must contain 1 to 4,095 bytes without a NUL byte.

## Sparse files

PulsarFS allocates disk space in 4 KiB blocks when you write data.
If you extend a file with `truncate`, the new full blocks stay empty.
These empty areas are called holes. A read from a hole returns zeros.
The volume limit applies to the logical file sizes, including holes.

This example creates a 12 KiB file and writes to its middle block.
The offsets and lengths are in bytes. The `blocks` value counts allocated
space in units of 512 bytes, as in Linux `stat`.

```sh
pulsarfs create "$api" /sparse
pulsarfs truncate "$api" /sparse 12288
pulsarfs write "$api" /sparse 4096 Hello
pulsarfs stat "$api" /sparse            # size=12288 blocks=8
pulsarfs seek "$api" /sparse 0 data     # 4096
pulsarfs seek "$api" /sparse 4096 hole  # 8192
pulsarfs punch "$api" /sparse 4096 4096
pulsarfs stat "$api" /sparse            # size=12288 blocks=0
```

On a mount, use [`SEEK_DATA` and `SEEK_HOLE`](https://man7.org/linux/man-pages/man2/lseek.2.html)
to locate data and holes. A block that contains only written zeros still
counts as data. The end of the file is the last hole.

Use [`fallocate --punch-hole`](https://man7.org/linux/man-pages/man2/fallocate.2.html)
to clear a range on a mount. This is the only supported `fallocate` mode.
Like `pulsarfs punch`, it releases whole blocks and sets the specified bytes
in partial blocks to zero. The file size stays the same. Both services record
the change in their journals. Earlier records still contain the original data.
You can [compact the journals](storage.md#compact-the-journals) to remove old records.
