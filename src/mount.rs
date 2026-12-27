//! Thin Linux FUSE adapter. Keep page, name and attribute caches out of the
//! coherence protocol until we have cross-mount invalidations.
use crate::fs::{
    Attr, BLOCK_SIZE, CAPACITY, Change, Entry, INODES, Kind, Reply, Request as Op, Seek,
};
use crate::{rpc, service::timestamp};
use fuser::*;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::ZERO;
const DIRECT: FopenFlags = FopenFlags::FOPEN_DIRECT_IO;

struct Mount {
    socket: PathBuf,
    uid: u32,
    gid: u32,
}

pub fn session(socket: &Path, dir: &Path) -> io::Result<Session<impl Filesystem>> {
    rpc::call(socket, Op::Sync)?;
    if dir.read_dir()?.next().is_some() {
        return Err(io::Error::other("mountpoint must be empty"));
    }
    let owner = std::fs::metadata("/proc/self")?;
    let fs = Mount {
        socket: socket.canonicalize()?,
        uid: owner.uid(),
        gid: owner.gid(),
    };
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("pulsarfs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoAtime,
    ];
    Session::new(fs, dir, &config)
}

fn entry(parent: INodeNo, name: &OsStr) -> Entry {
    Entry {
        parent: parent.0,
        name: name.as_bytes().to_vec(),
    }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Directory => FileType::Directory,
        Kind::File => FileType::RegularFile,
        Kind::Symlink => FileType::Symlink,
    }
}

impl Mount {
    fn call(&self, op: Op) -> Result<Reply, Errno> {
        rpc::call(&self.socket, op).map_err(Errno::from)
    }

    fn attr(&self, op: Op) -> Result<FileAttr, Errno> {
        let Reply::Attr(Attr {
            ino,
            size,
            blocks,
            kind,
            mode,
            mtime,
            links,
        }) = self.call(op)?
        else {
            return Err(Errno::EIO);
        };
        let time = UNIX_EPOCH + Duration::from_nanos(mtime);
        Ok(FileAttr {
            ino: INodeNo(ino),
            size,
            blocks,
            kind: file_type(kind),
            perm: mode,
            nlink: links,
            uid: self.uid,
            gid: self.gid,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            blksize: BLOCK_SIZE as u32,
            rdev: 0,
            flags: 0,
        })
    }

    fn empty(&self, op: Op, reply: ReplyEmpty) {
        match self.call(op) {
            Ok(_) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn respond_entry(&self, op: Op, reply: ReplyEntry) {
        match self.attr(op) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }
}

impl Filesystem for Mount {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Otherwise Linux would silently grant independent local locks on both
        // machines. Route both lock families here until a lock manager exists.
        config
            .add_capabilities(InitFlags::FUSE_POSIX_LOCKS | InitFlags::FUSE_FLOCK_LOCKS)
            .map_err(|_| io::Error::other("kernel lacks remote lock support"))
    }

    fn getlk(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: LockOwner,
        _: u64,
        _: u64,
        _: LockType,
        reply: ReplyLock,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn setlk(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: LockOwner,
        _: u64,
        _: u64,
        _: LockType,
        _: u32,
        _: bool,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOTSUP);
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.respond_entry(Op::Lookup(entry(parent, name)), reply);
    }

    fn symlink(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let change = Change::Symlink {
            entry: entry(parent, name),
            target: target.as_os_str().as_bytes().to_vec(),
        };
        self.respond_entry(Op::Change(change), reply);
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.call(Op::Readlink(ino.0)) {
            Ok(Reply::Data(target)) => reply.data(&target),
            Err(e) => reply.error(e),
            _ => reply.error(Errno::EIO),
        }
    }

    fn link(
        &self,
        _: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let change = Change::Link {
            ino: ino.0,
            entry: entry(newparent, newname),
        };
        self.respond_entry(Op::Change(change), reply);
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.attr(Op::Stat(ino.0)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        changes: SetAttr,
        _: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        if changes.uid.is_some_and(|id| id != self.uid)
            || changes.gid.is_some_and(|id| id != self.gid)
        {
            return reply.error(Errno::EPERM);
        }
        let mtime = match changes.mtime {
            None => None,
            Some(time) => {
                let t = match time {
                    TimeOrNow::Now => SystemTime::now(),
                    TimeOrNow::SpecificTime(t) => t,
                };
                let Ok(value) = timestamp(t) else {
                    return reply.error(Errno::EINVAL);
                };
                Some(value)
            }
        };
        let change = Change::Set {
            ino: ino.0,
            size: changes.size,
            mode: changes.mode.map(|m| m.bits()),
            mtime,
        };
        match self.attr(Op::Change(change)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let change = Change::Create {
            entry: entry(parent, name),
            dir: true,
            mode: mode.bits(),
        };
        self.respond_entry(Op::Change(change), reply);
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        _: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let change = Change::Create {
            entry: entry(parent, name),
            dir: false,
            mode: mode.bits(),
        };
        match self.attr(Op::Change(change)) {
            Ok(attr) => reply.created(&TTL, &attr, Generation(0), FileHandle(attr.ino.0), DIRECT),
            Err(e) => reply.error(e),
        }
    }

    fn open(&self, _: &Request, ino: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        match self.attr(Op::Stat(ino.0)) {
            Ok(a) if a.kind == FileType::Directory => reply.error(Errno::EISDIR),
            Ok(a) if a.kind == FileType::Symlink => reply.error(Errno::ELOOP),
            Ok(_) => reply.opened(FileHandle(ino.0), DIRECT),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        match self.call(Op::List(ino.0)) {
            Ok(Reply::Entries(entries)) => {
                for (i, (name, id, kind)) in entries.iter().enumerate().skip(offset as usize) {
                    if reply.add(
                        INodeNo(*id),
                        i as u64 + 1,
                        file_type(*kind),
                        OsStr::from_bytes(name),
                    ) {
                        break;
                    }
                }
                reply.ok();
            }
            Err(e) => reply.error(e),
            _ => reply.error(Errno::EIO),
        }
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.call(Op::Read {
            ino: ino.0,
            offset,
            size,
        }) {
            Ok(Reply::Data(data)) => reply.data(&data),
            Err(e) => reply.error(e),
            _ => reply.error(Errno::EIO),
        }
    }

    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        flags: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let offset = (flags.0 & libc::O_APPEND == 0).then_some(offset);
        let change = Change::Write {
            ino: ino.0,
            offset,
            data: data.to_vec(),
        };
        match self.call(Op::Change(change)) {
            Ok(Reply::Done) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
            _ => reply.error(Errno::EIO),
        }
    }

    fn fallocate(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        length: u64,
        mode: FallocateFlags,
        reply: ReplyEmpty,
    ) {
        let punch = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        if mode != punch {
            return reply.error(Errno::EOPNOTSUPP);
        }
        self.empty(
            Op::Change(Change::Punch {
                ino: ino.0,
                offset,
                length,
            }),
            reply,
        );
    }

    fn lseek(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        whence: Whence,
        reply: ReplyLseek,
    ) {
        let whence = match whence {
            Whence::Data => Seek::Data,
            Whence::Hole => Seek::Hole,
        };
        match self.call(Op::Seek {
            ino: ino.0,
            offset,
            whence,
        }) {
            Ok(Reply::Offset(position)) => reply.offset(position),
            Err(e) => reply.error(e),
            _ => reply.error(Errno::EIO),
        }
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.empty(
            Op::Change(Change::Remove {
                entry: entry(parent, name),
                dir: false,
            }),
            reply,
        );
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.empty(
            Op::Change(Change::Remove {
                entry: entry(parent, name),
                dir: true,
            }),
            reply,
        );
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return reply.error(Errno::EINVAL);
        }
        let change = Change::Rename {
            from: entry(parent, name),
            to: entry(newparent, newname),
            no_replace: flags.contains(RenameFlags::RENAME_NOREPLACE),
        };
        self.empty(Op::Change(change), reply);
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        self.empty(Op::Sync, reply);
    }

    fn fsyncdir(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        self.empty(Op::Sync, reply);
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        // Unlike Sync, this also works while the replica is offline.
        match self.call(Op::Quota) {
            Ok(Reply::Quota { bytes, inodes, .. }) => {
                let free = CAPACITY.saturating_sub(bytes) / BLOCK_SIZE;
                reply.statfs(
                    CAPACITY / BLOCK_SIZE,
                    free,
                    free,
                    INODES,
                    INODES.saturating_sub(inodes),
                    BLOCK_SIZE as u32,
                    255,
                    BLOCK_SIZE as u32,
                );
            }
            Err(e) => reply.error(e),
            _ => reply.error(Errno::EIO),
        }
    }
}
