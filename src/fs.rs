//! Deterministic inode state machine shared by both volumes and journal replay.
mod blocks;
mod path;

use crate::lease::{Action, Token};
use crate::locks::{Lock, Table};
pub use blocks::BLOCK_SIZE;
use blocks::Blocks;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::Arc;

pub const ROOT: u64 = 1;
pub const MAX_IO: usize = 1024 * 1024;
pub const CAPACITY: u64 = 64 * 1024 * 1024;
pub const INODES: u64 = 4096;
// In addition to one name per inode. Even with 255-byte names in a single
// directory, the complete listing must fit in one RPC frame.
pub const EXTRA_LINKS: u64 = 2048;
pub type Result<T> = std::result::Result<T, i32>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub parent: u64,
    pub name: Vec<u8>,
}

fn check_name(name: &[u8]) -> Result<()> {
    if name.len() > 255 {
        return Err(libc::ENAMETOOLONG);
    }
    if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0) {
        return Err(libc::EINVAL);
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Change {
    Create {
        entry: Entry,
        dir: bool,
        mode: u16,
    },
    Write {
        ino: u64,
        offset: Option<u64>,
        data: Vec<u8>,
    },
    Set {
        ino: u64,
        size: Option<u64>,
        mode: Option<u16>,
        mtime: Option<u64>,
    },
    Remove {
        entry: Entry,
        dir: bool,
    },
    Rename {
        from: Entry,
        to: Entry,
        no_replace: bool,
    },
    // Keep new variants at the end: postcard writes their index to the journal.
    Punch {
        ino: u64,
        offset: u64,
        length: u64,
    },
    Link {
        ino: u64,
        entry: Entry,
    },
    Symlink {
        entry: Entry,
        target: Vec<u8>,
    },
    // Only the offline maintenance command can originate this record.
    Reclaim,
    // Only the primary originates this record, for unlinked inodes that no
    // client holds open. The list keeps replay independent of open files.
    Purge {
        inodes: BTreeSet<u64>,
    },
    OpenLocks(u128),
    CloseLocks(u128),
    SetLock {
        id: u128,
        serial: u64,
        lock: Lock,
        unlock: bool,
    },
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub enum Seek {
    Data,
    Hole,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Change(Change),
    Lookup(Entry),
    Stat(u64),
    List(u64),
    Read { ino: u64, offset: u64, size: u32 },
    Sync,
    Seek { ino: u64, offset: u64, whence: Seek },
    Compact(Option<NonZeroU64>),
    Readlink(u64),
    Resolve { path: Vec<u8>, follow: bool },
    Quota,
    History,
    Lease(Token, Action),
    OpenLocks,
    GetLock { id: u128, lock: Lock },
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Directory,
    Symlink,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Attr {
    pub ino: u64,
    pub kind: Kind,
    pub size: u64,
    pub blocks: u64,
    pub mode: u16,
    pub mtime: u64,
    pub links: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Attr(Attr),
    Entries(Vec<(Vec<u8>, u64, Kind)>),
    Data(Vec<u8>),
    Usage {
        bytes: u64,
        inodes: u64,
    },
    Done,
    Offset(u64),
    Quota {
        bytes: u64,
        inodes: u64,
        unlinked_bytes: u64,
        unlinked_inodes: u64,
    },
    History {
        seq: u64,
        checkpoint: u64,
        first_digest: u64,
    },
    Session(u128),
    Conflict(Option<Lock>),
}

// Postcard encodes the first two tags as 0 and 1, exactly like the old
// directory flag. Keep the target inline and out of directory listings.
#[derive(Clone, Serialize, Deserialize)]
enum NodeKind {
    File,
    Directory,
    Symlink(Vec<u8>),
}

#[derive(Clone, Serialize, Deserialize)]
struct Node {
    ino: u64,
    kind: NodeKind,
    size: u64,
    mode: u16,
    mtime: u64,
    links: u32,
    // Only directories have a unique parent. For other inodes this field
    // records the last attachment (or ROOT after reclamation) and is never
    // used for path traversal.
    parent: u64,
    children: BTreeMap<Vec<u8>, u64>,
    data: Blocks,
}

impl Node {
    fn new(ino: u64, parent: u64, kind: NodeKind, mode: u16, mtime: u64) -> Self {
        let size = match &kind {
            NodeKind::Symlink(target) => target.len() as u64,
            _ => 0,
        };
        Self {
            ino,
            mode: mode & 0o777,
            size,
            mtime,
            links: if matches!(kind, NodeKind::Directory) {
                2
            } else {
                1
            },
            kind,
            parent,
            children: BTreeMap::new(),
            data: Blocks::default(),
        }
    }

    fn kind(&self) -> Kind {
        match self.kind {
            NodeKind::File => Kind::File,
            NodeKind::Directory => Kind::Directory,
            NodeKind::Symlink(_) => Kind::Symlink,
        }
    }

    fn is_dir(&self) -> bool {
        matches!(self.kind, NodeKind::Directory)
    }

    fn check_file(&self) -> Result<()> {
        match self.kind {
            NodeKind::File => Ok(()),
            NodeKind::Directory => Err(libc::EISDIR),
            NodeKind::Symlink(_) => Err(libc::ELOOP),
        }
    }

    fn valid_data(&self) -> bool {
        match &self.kind {
            NodeKind::File => self.data.valid(self.size),
            NodeKind::Directory => self.size == 0 && self.data.valid(0),
            NodeKind::Symlink(target) => {
                path::check_target(target).is_ok()
                    && self.mode == 0o777
                    && self.size == target.len() as u64
                    && self.data.valid(0)
            }
        }
    }

    fn attr(&self) -> Attr {
        Attr {
            ino: self.ino,
            kind: self.kind(),
            size: self.size,
            blocks: self.data.sectors(),
            mode: self.mode,
            mtime: self.mtime,
            links: self.links,
        }
    }
}

/// A clone is a cheap snapshot: it shares all inodes and blocks until
/// one of the two trees changes them.
#[derive(Clone, Serialize, Deserialize)]
pub struct Tree {
    nodes: BTreeMap<u64, Arc<Node>>,
    bytes: u64,
    // Preserve the allocator high-water mark even if the newest file is
    // reclaimed. Checkpoints store this separately to keep the v2/v3 layout.
    #[serde(skip)]
    pub(crate) retired: u64,
    #[serde(skip)]
    pub(crate) locks: Table,
}

impl Tree {
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::from([(
                ROOT,
                Arc::new(Node::new(ROOT, ROOT, NodeKind::Directory, 0o700, 0)),
            )]),
            bytes: 0,
            retired: 0,
            locks: Table::default(),
        }
    }

    pub fn has_symlinks(&self) -> bool {
        self.nodes
            .values()
            .any(|n| matches!(n.kind, NodeKind::Symlink(_)))
    }

    /// Highest inode number ever assigned.
    pub fn issued(&self) -> Option<u64> {
        self.retired.checked_add(self.nodes.len() as u64)
    }

    /// A replay can only advance the allocator, by at most one new inode
    /// per record. This check also applies when loading from the empty tree.
    pub fn valid_successor(&self, previous: &Self, records: u64) -> bool {
        let (Some(issued), Some(before)) = (self.issued(), previous.issued()) else {
            return false;
        };
        self.retired >= previous.retired
            && issued >= before
            && issued - before <= records
            && self.valid()
    }

    fn quota(&self) -> Reply {
        let mut unlinked_bytes = 0;
        let mut unlinked_inodes = 0;
        for node in self.nodes.values().filter(|n| n.links == 0) {
            unlinked_bytes += node.size;
            unlinked_inodes += 1;
        }
        Reply::Quota {
            bytes: self.bytes,
            inodes: self.nodes.len() as u64,
            unlinked_bytes,
            unlinked_inodes,
        }
    }

    fn reclaim(&mut self) {
        self.nodes.retain(|_, node| {
            if node.links == 0 {
                self.bytes -= node.size;
                self.retired += 1;
                return false;
            }
            // A surviving hard link's last attachment may have been in a
            // directory that is itself being reclaimed.
            if !node.is_dir() && node.parent != ROOT {
                Arc::make_mut(node).parent = ROOT;
            }
            true
        });
    }

    pub fn unlinked(&self) -> impl Iterator<Item = u64> {
        self.nodes.values().filter(|n| n.links == 0).map(|n| n.ino)
    }

    fn purge(&mut self, inodes: &BTreeSet<u64>) -> Result<()> {
        for &ino in inodes {
            if self.node(ino)?.links != 0 {
                return Err(libc::EBUSY);
            }
        }
        for ino in inodes {
            if let Some(node) = self.nodes.remove(ino) {
                self.bytes -= node.size;
                self.retired += 1;
            }
        }
        // A hard link or an unlinked inode that is still open may have been
        // last attached to a directory that is now gone.
        for node in self.nodes.values_mut() {
            if inodes.contains(&node.parent) {
                Arc::make_mut(node).parent = ROOT;
            }
        }
        Ok(())
    }

    // Derive the budget from the bounded inode table on link creation.
    // Unlink and rename release slots without a separate persistent counter.
    fn extra_links(&self) -> u64 {
        self.nodes
            .values()
            .filter(|node| !node.is_dir())
            .map(|node| u64::from(node.links.saturating_sub(1)))
            .sum()
    }

    /// Check the invariants normally enforced by apply() before accepting a
    /// checkpoint. Walk from the root iteratively, even for very deep trees.
    pub fn valid(&self) -> bool {
        let Some(issued) = self.issued() else {
            return false;
        };
        if !self.locks.valid(|ino| self.file(ino).is_ok())
            || self.nodes.is_empty()
            || self.nodes.len() as u64 > INODES
            || self.extra_links() > EXTRA_LINKS
        {
            return false;
        }
        // Count names independently of the stored link counts. Files and
        // symbolic links can appear more than once across directories.
        let mut names = BTreeMap::from([(ROOT, 1u32)]);
        let mut pending = vec![ROOT];
        while let Some(ino) = pending.pop() {
            let Ok(dir) = self.directory(ino) else {
                return false;
            };
            let mut links = 2;
            for (name, &id) in &dir.children {
                let Some(child) = self.nodes.get(&id) else {
                    return false;
                };
                if check_name(name).is_err() {
                    return false;
                }
                let count = names.entry(id).or_default();
                *count += 1;
                if child.is_dir() {
                    if child.parent != ino || *count != 1 {
                        return false;
                    }
                    links += 1;
                    pending.push(id);
                } else if *count > child.links {
                    return false;
                }
            }
            if dir.links != links {
                return false;
            }
        }
        let mut bytes = 0;
        for (&ino, node) in &self.nodes {
            // Without retired inodes this still requires consecutive IDs.
            if !(ROOT..=issued).contains(&ino)
                || node.ino != ino
                || node.mode > 0o777
                || (ino == ROOT && node.parent != ROOT)
                || !self.nodes.get(&node.parent).is_some_and(|n| n.is_dir())
                || (node.is_dir() && (node.links != 0) != names.contains_key(&ino))
                || (!node.is_dir() && node.links != names.get(&ino).copied().unwrap_or(0))
                || ((!node.is_dir() || node.links == 0) && !node.children.is_empty())
                || node.size > CAPACITY - bytes
                || !node.valid_data()
            {
                return false;
            }
            bytes += node.size;
        }
        self.bytes == bytes
    }

    fn node(&self, ino: u64) -> Result<&Node> {
        self.nodes.get(&ino).map(Arc::as_ref).ok_or(libc::ENOENT)
    }

    fn file(&self, ino: u64) -> Result<&Node> {
        let n = self.node(ino)?;
        n.check_file()?;
        Ok(n)
    }

    fn directory(&self, ino: u64) -> Result<&Node> {
        let n = self.node(ino)?;
        if !n.is_dir() {
            return Err(libc::ENOTDIR);
        }
        if n.links == 0 {
            return Err(libc::ENOENT);
        }
        Ok(n)
    }

    fn lookup(&self, entry: &Entry) -> Result<Option<u64>> {
        check_name(&entry.name)?;
        Ok(self
            .directory(entry.parent)?
            .children
            .get(&entry.name)
            .copied())
    }

    pub fn query(&self, request: Request) -> Result<Reply> {
        match request {
            Request::Lookup(entry) => {
                let ino = self.lookup(&entry)?.ok_or(libc::ENOENT)?;
                Ok(Reply::Attr(self.nodes[&ino].attr()))
            }
            Request::Stat(ino) => Ok(Reply::Attr(self.node(ino)?.attr())),
            Request::Resolve { path, follow } => {
                Ok(Reply::Attr(self.resolve(&path, follow)?.attr()))
            }
            Request::Readlink(ino) => match &self.node(ino)?.kind {
                NodeKind::Symlink(target) => Ok(Reply::Data(target.clone())),
                _ => Err(libc::EINVAL),
            },
            Request::List(ino) => {
                let n = self.directory(ino)?;
                let mut entries = vec![
                    (b".".to_vec(), ino, Kind::Directory),
                    (b"..".to_vec(), n.parent, Kind::Directory),
                ];
                entries.extend(
                    n.children
                        .iter()
                        .map(|(name, &id)| (name.clone(), id, self.nodes[&id].kind())),
                );
                Ok(Reply::Entries(entries))
            }
            Request::Read { ino, offset, size } => {
                let n = self.file(ino)?;
                if offset >= n.size || size == 0 {
                    return Ok(Reply::Data(Vec::new()));
                }
                let end = (offset + u64::from(size).min(MAX_IO as u64)).min(n.size);
                Ok(Reply::Data(n.data.read(offset, end)))
            }
            Request::Seek {
                ino,
                offset,
                whence,
            } => {
                let n = self.file(ino)?;
                n.data.seek(offset, n.size, whence).map(Reply::Offset)
            }
            Request::Sync => Ok(Reply::Usage {
                bytes: self.bytes,
                inodes: self.nodes.len() as u64,
            }),
            Request::Quota => Ok(self.quota()),
            Request::GetLock { id, lock } => {
                self.file(lock.owner.ino)?;
                self.locks.conflict(id, lock).map(Reply::Conflict)
            }
            Request::Lease(..)
            | Request::OpenLocks
            | Request::Change(_)
            | Request::Compact(_)
            | Request::History => Err(libc::EINVAL),
        }
    }

    fn resize(&mut self, ino: u64, size: u64, now: u64) -> Result<()> {
        let n = self
            .nodes
            .get_mut(&ino)
            .map(Arc::make_mut)
            .ok_or(libc::ENOENT)?;
        n.check_file()?;
        if size > CAPACITY {
            return Err(libc::EFBIG);
        }
        let total = self.bytes - n.size + size;
        if total > CAPACITY {
            return Err(libc::ENOSPC);
        }
        if size < n.size {
            n.data.truncate(size);
        }
        n.size = size;
        n.mtime = now;
        self.bytes = total;
        Ok(())
    }

    fn attach(&mut self, entry: Entry, ino: u64, now: u64) {
        let n = self.nodes.get_mut(&ino).map(Arc::make_mut).unwrap();
        n.parent = entry.parent;
        let dir = n.is_dir();
        let parent = self
            .nodes
            .get_mut(&entry.parent)
            .map(Arc::make_mut)
            .unwrap();
        parent.children.insert(entry.name, ino);
        parent.links += u32::from(dir);
        parent.mtime = now;
    }

    fn detach(&mut self, entry: &Entry, dir: bool, now: u64) {
        let parent = self
            .nodes
            .get_mut(&entry.parent)
            .map(Arc::make_mut)
            .unwrap();
        parent.children.remove(&entry.name);
        parent.links -= u32::from(dir);
        parent.mtime = now;
    }

    fn remove(&mut self, entry: &Entry, ino: u64, dir: bool, now: u64) -> Result<()> {
        let n = self.nodes.get_mut(&ino).map(Arc::make_mut).unwrap();
        if dir != n.is_dir() {
            return Err(if dir { libc::ENOTDIR } else { libc::EISDIR });
        }
        if !n.children.is_empty() {
            return Err(libc::ENOTEMPTY);
        }
        n.links = if dir { 0 } else { n.links - 1 };
        self.detach(entry, dir, now);
        Ok(())
    }

    fn create(&mut self, entry: Entry, kind: NodeKind, mode: u16, now: u64) -> Result<Reply> {
        if self.lookup(&entry)?.is_some() {
            return Err(libc::EEXIST);
        }
        let ino = self
            .issued()
            .and_then(|n| n.checked_add(1))
            .ok_or(libc::ENOSPC)?;
        let node = Node::new(ino, entry.parent, kind, mode, now);
        if self.nodes.len() as u64 >= INODES || node.size > CAPACITY - self.bytes {
            return Err(libc::ENOSPC);
        }
        self.bytes += node.size;
        self.nodes.insert(ino, Arc::new(node));
        self.attach(entry, ino, now);
        Ok(Reply::Attr(self.nodes[&ino].attr()))
    }

    /// Check all fallible preconditions before changing the tree.
    pub fn apply(&mut self, change: Change, now: u64) -> Result<Reply> {
        match change {
            Change::OpenLocks(id) => self.locks.open(id),
            Change::CloseLocks(id) => self.locks.close(id),
            Change::SetLock {
                id,
                serial,
                lock,
                unlock,
            } => {
                self.file(lock.owner.ino)?;
                self.locks.set(id, serial, lock, unlock)
            }
            Change::Reclaim => {
                self.locks = Table::default();
                self.reclaim();
                Ok(Reply::Done)
            }
            Change::Purge { inodes } => {
                self.purge(&inodes)?;
                self.locks.purge(&inodes);
                Ok(Reply::Done)
            }
            Change::Create { entry, dir, mode } => {
                let kind = if dir {
                    NodeKind::Directory
                } else {
                    NodeKind::File
                };
                self.create(entry, kind, mode, now)
            }
            Change::Symlink { entry, target } => {
                path::check_target(&target)?;
                self.create(entry, NodeKind::Symlink(target), 0o777, now)
            }
            Change::Link { ino, entry } => {
                let source = self.node(ino)?;
                if source.links == 0 {
                    // Retained open inodes cannot be brought back by a stale lookup.
                    return Err(libc::ENOENT);
                }
                if source.is_dir() {
                    return Err(libc::EPERM);
                }
                if self.lookup(&entry)?.is_some() {
                    return Err(libc::EEXIST);
                }
                if self.extra_links() >= EXTRA_LINKS {
                    return Err(libc::ENOSPC);
                }
                self.nodes.get_mut(&ino).map(Arc::make_mut).unwrap().links += 1;
                self.attach(entry, ino, now);
                Ok(Reply::Attr(self.nodes[&ino].attr()))
            }
            Change::Write { ino, offset, data } => {
                let n = self.file(ino)?;
                if data.len() > MAX_IO {
                    return Err(libc::EFBIG);
                }
                if data.is_empty() {
                    return Ok(Reply::Done);
                }
                // O_APPEND resolves the offset here, under the same ordering as writes.
                let start = offset.unwrap_or(n.size);
                let end = start.checked_add(data.len() as u64).ok_or(libc::EFBIG)?;
                self.resize(ino, end.max(n.size), now)?;
                self.nodes
                    .get_mut(&ino)
                    .map(Arc::make_mut)
                    .unwrap()
                    .data
                    .write(start, &data);
                Ok(Reply::Done)
            }
            Change::Punch {
                ino,
                offset,
                length,
            } => {
                let n = self
                    .nodes
                    .get_mut(&ino)
                    .map(Arc::make_mut)
                    .ok_or(libc::ENOENT)?;
                n.check_file()?;
                if length == 0 {
                    return Err(libc::EINVAL);
                }
                let end = offset.checked_add(length).ok_or(libc::EFBIG)?;
                if offset < n.size {
                    // Bound work by the file, but allow a full final block to
                    // be deallocated when the requested range extends past EOF.
                    n.data
                        .punch(offset, end.min(n.size.next_multiple_of(BLOCK_SIZE)));
                    n.mtime = now;
                }
                Ok(Reply::Done)
            }
            Change::Set {
                ino,
                size,
                mode,
                mtime,
            } => {
                if let Some(size) = size {
                    self.resize(ino, size, now)?;
                }
                let n = self
                    .nodes
                    .get_mut(&ino)
                    .map(Arc::make_mut)
                    .ok_or(libc::ENOENT)?;
                if let Some(mode) = mode {
                    if matches!(n.kind, NodeKind::Symlink(_)) {
                        return Err(libc::EOPNOTSUPP);
                    }
                    n.mode = mode & 0o777;
                }
                if let Some(time) = mtime {
                    n.mtime = time;
                }
                Ok(Reply::Attr(n.attr()))
            }
            Change::Remove { entry, dir } => {
                let ino = self.lookup(&entry)?.ok_or(libc::ENOENT)?;
                self.remove(&entry, ino, dir, now)?;
                Ok(Reply::Done)
            }
            Change::Rename {
                from,
                to,
                no_replace,
            } => {
                let ino = self.lookup(&from)?.ok_or(libc::ENOENT)?;
                let target = self.lookup(&to)?;
                if no_replace && target.is_some() {
                    return Err(libc::EEXIST);
                }
                if target == Some(ino) {
                    return Ok(Reply::Done);
                }
                let dir = self.nodes[&ino].is_dir();
                let mut ancestor = to.parent;
                while ancestor != ROOT {
                    if ancestor == ino {
                        return Err(libc::EINVAL);
                    }
                    ancestor = self.nodes[&ancestor].parent;
                }
                if let Some(target) = target {
                    self.remove(&to, target, dir, now)?;
                }
                self.detach(&from, dir, now);
                self.attach(to, ino, now);
                Ok(Reply::Done)
            }
        }
    }
}

#[test]
fn checkpoint_rejects_malformed_symlink_inodes() {
    let mut link = Node::new(2, ROOT, NodeKind::Symlink(vec![b'f']), 0o777, 1);
    assert!(link.valid_data());
    link.kind = NodeKind::Symlink(vec![0]);
    assert!(!link.valid_data());
    link.kind = NodeKind::Symlink(b"ok".to_vec());
    assert!(!link.valid_data()); // Wrong size.
    link.size = 2;
    link.mode = 0o644;
    assert!(!link.valid_data());
    link.mode = 0o777;
    link.data.write(0, b"x");
    assert!(!link.valid_data());
}

#[test]
fn checkpoint_rejects_wrong_link_counts_and_directory_aliases() {
    let mut tree = Tree::new();
    let entry = |name: u8| Entry {
        parent: ROOT,
        name: vec![name],
    };
    for (ino, kind) in [(2, NodeKind::File), (3, NodeKind::Directory)] {
        tree.nodes
            .insert(ino, Arc::new(Node::new(ino, ROOT, kind, 0o700, 1)));
        tree.attach(entry(ino as u8), ino, 1);
    }
    assert!(tree.valid());
    tree.attach(entry(b'f'), 2, 2);
    assert!(!tree.valid()); // Two names, one recorded link.
    tree.nodes.get_mut(&2).map(Arc::make_mut).unwrap().links = 3;
    assert!(!tree.valid());
    tree.nodes.get_mut(&2).map(Arc::make_mut).unwrap().links = 2;
    assert!(tree.valid());
    tree.attach(entry(b'd'), 3, 3);
    assert!(!tree.valid());
}
