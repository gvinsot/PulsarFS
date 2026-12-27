//! Thin Linux FUSE adapter. Keep page, name and attribute caches out of the
//! coherence protocol until we have cross-mount invalidations.
mod locking;
use crate::fs::{Attr, BLOCK_SIZE, Change, Entry, Ids, Kind, New, Reply, Request as Op, Seek};
use crate::locks::{Lock, Owner as LockKey};
use crate::{lease, rpc, service::timestamp};
use fuser::*;
use locking::Event;
pub(crate) use locking::watch;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::ZERO;
const DIRECT: FopenFlags = FopenFlags::FOPEN_DIRECT_IO;

/// The part of a directory read through one open handle. Offsets refer to
/// this list, so a program can delete entries between two calls without
/// skipping others. Pages are fetched as the program advances.
#[derive(Default)]
struct Listing {
    entries: Vec<(Vec<u8>, u64, Kind)>,
    complete: bool,
}

#[derive(Default)]
struct Handles {
    last: u64,
    open: HashMap<u64, (u64, Listing)>,
}

struct Mount {
    api: rpc::Client,
    session: lease::Session,
    locks: std::sync::mpsc::Sender<Event>,
    // Shown for inodes from earlier versions, which recorded no owner.
    unowned: Ids,
    directories: Mutex<Handles>,
}

pub(crate) fn filesystem(api: &rpc::Client) -> io::Result<impl Filesystem + use<>> {
    // A readable, confirmed root is sufficient. The primary authorizes
    // writes per request, including after a change of mandate or policy.
    let Reply::Attr(root) = api.call(Op::Stat(crate::fs::ROOT))? else {
        return Err(rpc::invalid("missing PulsarFS root"));
    };
    if root.ino != crate::fs::ROOT || root.kind != Kind::Directory {
        return Err(rpc::invalid("invalid PulsarFS root"));
    }
    Ok(Mount {
        api: api.clone(),
        session: lease::Session::connect(api.clone())?,
        locks: locking::worker(api.clone())?,
        unowned: Ids::current()?,
        directories: Mutex::default(),
    })
}

/// Linux checks owners and permissions on every node, always with current
/// attributes because their cache lifetime is zero. Without `shared`, it also
/// refuses all users except the one who mounts.
pub fn session(
    api: &rpc::Client,
    dir: &Path,
    shared: bool,
) -> io::Result<Session<impl Filesystem>> {
    if dir.read_dir()?.next().is_some() {
        return Err(io::Error::other("mountpoint must be empty"));
    }
    let mut config = Config::default();
    if shared {
        config.acl = SessionACL::All;
    }
    config.mount_options = vec![
        MountOption::FSName("pulsarfs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoAtime,
    ];
    Session::new(filesystem(api)?, dir, &config)
}

fn entry(parent: INodeNo, name: &OsStr) -> Entry {
    Entry {
        parent: parent.0,
        name: name.as_bytes().to_vec(),
    }
}

/// The kernel's choice for a new inode: the caller's file system IDs.
fn ids(owner: Owner) -> Ids {
    Ids {
        uid: owner.uid,
        gid: owner.gid,
    }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Directory => FileType::Directory,
        Kind::File => FileType::RegularFile,
        Kind::Symlink => FileType::Symlink,
    }
}

/// Another node can replace a file between the kernel's lookup and the use of
/// its inode. ESTALE makes Linux look up the path again, ENOENT would not.
fn stale(error: Errno) -> Errno {
    if error.code() == libc::ENOENT {
        Errno::ESTALE
    } else {
        error
    }
}

impl Mount {
    // Inode numbers are never reused. Never reopen by pathname after a
    // promotion, since the path may already refer to a replacement.
    fn open_file(&self, ino: INodeNo, handle: FileHandle) -> bool {
        handle.0 == ino.0 && self.session.holds(ino.0)
    }

    fn directories(&self) -> MutexGuard<'_, Handles> {
        self.directories
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Fetch the next page of a listing, continuing after its last name.
    fn extend(&self, ino: u64, listing: &mut Listing) -> Result<(), Errno> {
        let after = listing.entries.last().map(|(name, _, _)| name.clone());
        let Reply::Entries(entries, more) = self.call(Op::List { ino, after })? else {
            return Err(Errno::EIO);
        };
        listing.entries.extend(entries);
        listing.complete = !more;
        Ok(())
    }

    fn call(&self, op: Op) -> Result<Reply, Errno> {
        self.api.call(op).map_err(Errno::from)
    }

    fn attr(&self, op: Op) -> Result<FileAttr, Errno> {
        match self.call(op)? {
            Reply::Attr(attr) => Ok(self.file_attr(attr)),
            _ => Err(Errno::EIO),
        }
    }

    fn file_attr(&self, attr: Attr) -> FileAttr {
        let Attr {
            ino,
            size,
            blocks,
            kind,
            mode,
            mtime,
            links,
            owner,
        } = attr;
        let Ids { uid, gid } = owner.unwrap_or(self.unowned);
        let time = UNIX_EPOCH + Duration::from_nanos(mtime);
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks,
            kind: file_type(kind),
            perm: mode,
            nlink: links,
            uid,
            gid,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            blksize: BLOCK_SIZE as u32,
            rdev: 0,
            flags: 0,
        }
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
        // machines. Route both lock families to the primary.
        config
            .add_capabilities(InitFlags::FUSE_POSIX_LOCKS | InitFlags::FUSE_FLOCK_LOCKS)
            .map_err(|_| io::Error::other("kernel lacks remote lock support"))
    }

    fn destroy(&self) {
        let (done, rx) = std::sync::mpsc::channel();
        let _ = self.locks.send(Event::Shutdown(done));
        let _ = rx.recv_timeout(Duration::from_secs(2));
    }

    fn getlk(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        owner: LockOwner,
        start: u64,
        end: u64,
        typ: LockType,
        reply: ReplyLock,
    ) {
        let lock = Lock {
            owner: LockKey {
                ino: ino.0,
                flock: false,
                kernel: owner.0,
            },
            start,
            end,
            write: typ == LockType::Write,
            pid: 0,
        };
        let _ = self.locks.send(Event::Get(lock, reply));
    }

    fn setlk(
        &self,
        req: &Request,
        ino: INodeNo,
        _: FileHandle,
        owner: LockOwner,
        start: u64,
        end: u64,
        typ: LockType,
        pid: u32,
        wait: bool,
        reply: ReplyEmpty,
    ) {
        let lock = Lock {
            owner: LockKey {
                ino: ino.0,
                flock: false,
                kernel: owner.0,
            },
            start,
            end,
            write: typ == LockType::Write,
            pid,
        };
        let _ = self
            .locks
            .send(Event::Set(req.request_id(), lock, typ, wait, reply));
    }

    fn flock(
        &self,
        req: &Request,
        ino: INodeNo,
        _: FileHandle,
        owner: LockOwner,
        typ: LockType,
        pid: u32,
        wait: bool,
        reply: ReplyEmpty,
    ) {
        let key = LockKey {
            ino: ino.0,
            flock: true,
            kernel: owner.0,
        };
        let lock = Lock {
            write: typ == LockType::Write,
            pid,
            ..Lock::whole(key)
        };
        let _ = self
            .locks
            .send(Event::Set(req.request_id(), lock, typ, wait, reply));
    }

    fn interrupt(&self, _: &Request, id: RequestId) -> Result<(), Errno> {
        let _ = self.locks.send(Event::Interrupt(id));
        Ok(())
    }

    fn flush(&self, _: &Request, ino: INodeNo, _: FileHandle, owner: LockOwner, reply: ReplyEmpty) {
        let key = LockKey {
            ino: ino.0,
            flock: false,
            kernel: owner.0,
        };
        let _ = self.locks.send(Event::Close(key, reply));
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
        owner: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let change = Change::Make {
            entry: entry(parent, name),
            new: New::Symlink(target.as_os_str().as_bytes().to_vec()),
            mode: 0o777,
            owner: ids(owner),
        };
        self.respond_entry(Op::Change(change), reply);
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.call(Op::Readlink(ino.0)) {
            Ok(Reply::Data(target)) => reply.data(&target),
            Err(e) => reply.error(stale(e)),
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
            Err(e) => reply.error(stale(e)),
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
        // Linux has already checked that the caller may change these.
        let change = Change::SetAttr {
            ino: ino.0,
            size: changes.size,
            mode: changes.mode.map(|m| m.bits()),
            mtime,
            uid: changes.uid,
            gid: changes.gid,
            unowned: Some(self.unowned),
        };
        match self.attr(Op::Change(change)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(stale(e)),
        }
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        owner: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let change = Change::Make {
            entry: entry(parent, name),
            new: New::Directory,
            mode: mode.bits(),
            owner: ids(owner),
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
        owner: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let entry = entry(parent, name);
        match self.session.create(entry, mode.bits(), ids(owner)) {
            Ok(attr) => {
                let attr = self.file_attr(attr);
                reply.created(&TTL, &attr, Generation(0), FileHandle(attr.ino.0), DIRECT);
            }
            Err(e) => reply.error(e.into()),
        }
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let opened = if flags.0 & libc::O_ACCMODE == libc::O_RDONLY {
            self.session.open(ino.0)
        } else {
            self.session.open_write(ino.0)
        };
        let error = match opened.map(|a| a.kind) {
            Ok(Kind::File) => return reply.opened(FileHandle(ino.0), DIRECT),
            Err(e) => return reply.error(stale(e.into())),
            Ok(Kind::Directory) => Errno::EISDIR,
            Ok(Kind::Symlink) => Errno::ELOOP,
        };
        self.session.close(ino.0);
        reply.error(error);
    }

    // Linux sends this once per open, after the last descriptor or mapping
    // that shares it is gone, even if the process was killed.
    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        owner: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.session.close(ino.0);
        if let Some(owner) = owner {
            let key = LockKey {
                ino: ino.0,
                flock: true,
                kernel: owner.0,
            };
            let _ = self.locks.send(Event::Close(key, reply));
        } else {
            reply.ok();
        }
    }

    fn opendir(&self, _: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        match self.session.open(ino.0) {
            Ok(_) => {
                let mut handles = self.directories();
                handles.last += 1;
                let id = handles.last;
                handles.open.insert(id, (ino.0, Listing::default()));
                reply.opened(FileHandle(id), FopenFlags::empty());
            }
            Err(e) => reply.error(stale(e.into())),
        }
    }

    fn releasedir(
        &self,
        _: &Request,
        ino: INodeNo,
        handle: FileHandle,
        _: OpenFlags,
        reply: ReplyEmpty,
    ) {
        {
            let mut handles = self.directories();
            if !matches!(handles.open.get(&handle.0), Some((opened, _)) if *opened == ino.0) {
                return reply.error(Errno::EBADF);
            }
            handles.open.remove(&handle.0);
        }
        self.session.close(ino.0);
        reply.ok();
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        handle: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let mut handles = self.directories();
        let Some((opened, listing)) = handles.open.get_mut(&handle.0) else {
            return reply.error(Errno::EBADF);
        };
        if *opened != ino.0 {
            return reply.error(Errno::ESTALE);
        }
        if offset == 0 {
            // rewinddir() must show the current contents.
            *listing = Listing::default();
        }
        for i in offset.. {
            while i >= listing.entries.len() as u64 && !listing.complete {
                if let Err(e) = self.extend(ino.0, listing) {
                    return reply.error(stale(e));
                }
            }
            let Some((name, id, kind)) = listing.entries.get(i as usize) else {
                break;
            };
            let name = OsStr::from_bytes(name);
            if reply.add(INodeNo(*id), i + 1, file_type(*kind), name) {
                break;
            }
        }
        reply.ok();
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        handle: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if !self.open_file(ino, handle) {
            return reply.error(Errno::ESTALE);
        }
        match self.call(Op::Read {
            ino: ino.0,
            offset,
            size,
        }) {
            Ok(Reply::Data(data)) => reply.data(&data),
            Err(e) => reply.error(stale(e)),
            _ => reply.error(Errno::EIO),
        }
    }

    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        handle: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        flags: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        if !self.open_file(ino, handle) {
            return reply.error(Errno::ESTALE);
        }
        let offset = (flags.0 & libc::O_APPEND == 0).then_some(offset);
        let change = Change::Write {
            ino: ino.0,
            offset,
            data: data.to_vec(),
        };
        match self.call(Op::Change(change)) {
            Ok(Reply::Done) => reply.written(data.len() as u32),
            Err(e) => reply.error(stale(e)),
            _ => reply.error(Errno::EIO),
        }
    }

    fn fallocate(
        &self,
        _: &Request,
        ino: INodeNo,
        handle: FileHandle,
        offset: u64,
        length: u64,
        mode: FallocateFlags,
        reply: ReplyEmpty,
    ) {
        if !self.open_file(ino, handle) {
            return reply.error(Errno::ESTALE);
        }
        let punch = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        if mode != punch {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let change = Change::Punch {
            ino: ino.0,
            offset,
            length,
        };
        match self.call(Op::Change(change)) {
            Ok(_) => reply.ok(),
            Err(e) => reply.error(stale(e)),
        }
    }

    fn lseek(
        &self,
        _: &Request,
        ino: INodeNo,
        handle: FileHandle,
        offset: u64,
        whence: Whence,
        reply: ReplyLseek,
    ) {
        if !self.open_file(ino, handle) {
            return reply.error(Errno::ESTALE);
        }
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
            Err(e) => reply.error(stale(e)),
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

    fn fsync(&self, _: &Request, ino: INodeNo, handle: FileHandle, _: bool, reply: ReplyEmpty) {
        if !self.open_file(ino, handle) {
            return reply.error(Errno::ESTALE);
        }
        self.empty(Op::Sync, reply);
    }

    fn fsyncdir(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        self.empty(Op::Sync, reply);
    }

    /// Linux passes the inode the caller asked about. A container only sees
    /// its own volume directory, so `df` there shows the limits of that volume.
    fn statfs(&self, _: &Request, ino: INodeNo, reply: ReplyStatfs) {
        // Unlike Sync, this also works while the replica is offline.
        match self.call(Op::Volume(ino.0)) {
            Ok(Reply::Volume {
                limits,
                bytes,
                inodes,
                ..
            }) => {
                let free = limits.bytes.saturating_sub(bytes) / BLOCK_SIZE;
                reply.statfs(
                    limits.bytes / BLOCK_SIZE,
                    free,
                    free,
                    limits.inodes,
                    limits.inodes.saturating_sub(inodes),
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
