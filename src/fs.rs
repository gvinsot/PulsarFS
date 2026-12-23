//! Deterministic inode state machine shared by both volumes and journal replay.
mod blocks;

pub use blocks::BLOCK_SIZE;
use blocks::Blocks;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const ROOT: u64 = 1;
pub const MAX_IO: usize = 1024 * 1024;
pub const CAPACITY: u64 = 64 * 1024 * 1024;
pub const INODES: u64 = 4096;
// In addition to one name per inode. Even with 255-byte names in a single
// directory, the complete listing must fit in one RPC frame.
pub const EXTRA_LINKS: u64 = 2048;
pub type Result<T> = std::result::Result<T, i32>;

#[derive(Debug, Serialize, Deserialize)]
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
    Compact,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Attr {
    pub ino: u64,
    pub dir: bool,
    pub size: u64,
    pub blocks: u64,
    pub mode: u16,
    pub mtime: u64,
    pub links: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Reply {
    Attr(Attr),
    Entries(Vec<(Vec<u8>, u64, bool)>),
    Data(Vec<u8>),
    Usage { bytes: u64, inodes: u64 },
    Done,
    Offset(u64),
}

#[derive(Serialize, Deserialize)]
struct Node {
    ino: u64,
    dir: bool,
    size: u64,
    mode: u16,
    mtime: u64,
    links: u32,
    // Only directories have a unique parent. For regular files this field
    // records the last attachment and is never used for path traversal.
    parent: u64,
    children: BTreeMap<Vec<u8>, u64>,
    data: Blocks,
}

impl Node {
    fn new(ino: u64, parent: u64, dir: bool, mode: u16, mtime: u64) -> Self {
        Self {
            ino,
            dir,
            mode: mode & 0o777,
            size: 0,
            mtime,
            links: if dir { 2 } else { 1 },
            parent,
            children: BTreeMap::new(),
            data: Blocks::default(),
        }
    }

    fn attr(&self) -> Attr {
        Attr {
            ino: self.ino,
            dir: self.dir,
            size: self.size,
            blocks: self.data.sectors(),
            mode: self.mode,
            mtime: self.mtime,
            links: self.links,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Tree {
    // Inodes are never reused. Keeping unlinked inodes alive preserves open
    // descriptors across mounts, at the cost of counting them against quota.
    nodes: BTreeMap<u64, Node>,
    bytes: u64,
}

impl Tree {
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::from([(ROOT, Node::new(ROOT, ROOT, true, 0o700, 0))]),
            bytes: 0,
        }
    }

    // Derive the budget from the bounded inode table on link creation.
    // Unlink and rename release slots without a separate persistent counter.
    fn extra_links(&self) -> u64 {
        self.nodes
            .values()
            .filter(|node| !node.dir)
            .map(|node| u64::from(node.links.saturating_sub(1)))
            .sum()
    }

    /// Check the invariants normally enforced by apply() before accepting a
    /// checkpoint. Walk from the root iteratively, even for very deep trees.
    pub fn valid(&self) -> bool {
        if self.nodes.is_empty()
            || self.nodes.len() as u64 > INODES
            || self.extra_links() > EXTRA_LINKS
        {
            return false;
        }
        // Count names independently of the stored link counts. Only files
        // can appear more than once, even across different directories.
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
                if child.dir {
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
        for (expected, (&ino, node)) in (ROOT..).zip(&self.nodes) {
            if ino != expected
                || node.ino != ino
                || node.mode > 0o777
                || (ino == ROOT && node.parent != ROOT)
                || !self
                    .nodes
                    .get(&node.parent)
                    .is_some_and(|parent| parent.dir)
                || (node.dir && (node.links != 0) != names.contains_key(&ino))
                || (!node.dir && node.links != names.get(&ino).copied().unwrap_or(0))
                || ((!node.dir || node.links == 0) && !node.children.is_empty())
                || (node.dir && node.size != 0)
                || node.size > CAPACITY - bytes
                || !node.data.valid(node.size)
            {
                return false;
            }
            bytes += node.size;
        }
        self.bytes == bytes
    }

    fn node(&self, ino: u64) -> Result<&Node> {
        self.nodes.get(&ino).ok_or(libc::ENOENT)
    }

    fn file(&self, ino: u64) -> Result<&Node> {
        let n = self.node(ino)?;
        if n.dir {
            return Err(libc::EISDIR);
        }
        Ok(n)
    }

    fn directory(&self, ino: u64) -> Result<&Node> {
        let n = self.node(ino)?;
        if !n.dir {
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
            Request::List(ino) => {
                let n = self.directory(ino)?;
                let mut entries =
                    vec![(b".".to_vec(), ino, true), (b"..".to_vec(), n.parent, true)];
                entries.extend(
                    n.children
                        .iter()
                        .map(|(name, &id)| (name.clone(), id, self.nodes[&id].dir)),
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
            Request::Change(_) | Request::Compact => Err(libc::EINVAL),
        }
    }

    fn resize(&mut self, ino: u64, size: u64, now: u64) -> Result<()> {
        let n = self.nodes.get_mut(&ino).ok_or(libc::ENOENT)?;
        if n.dir {
            return Err(libc::EISDIR);
        }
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
        let n = self.nodes.get_mut(&ino).unwrap();
        n.parent = entry.parent;
        let dir = n.dir;
        let parent = self.nodes.get_mut(&entry.parent).unwrap();
        parent.children.insert(entry.name, ino);
        parent.links += u32::from(dir);
        parent.mtime = now;
    }

    fn detach(&mut self, entry: &Entry, dir: bool, now: u64) {
        let parent = self.nodes.get_mut(&entry.parent).unwrap();
        parent.children.remove(&entry.name);
        parent.links -= u32::from(dir);
        parent.mtime = now;
    }

    fn remove(&mut self, entry: &Entry, ino: u64, dir: bool, now: u64) -> Result<()> {
        let n = self.nodes.get_mut(&ino).unwrap();
        if dir != n.dir {
            return Err(if dir { libc::ENOTDIR } else { libc::EISDIR });
        }
        if !n.children.is_empty() {
            return Err(libc::ENOTEMPTY);
        }
        n.links = if dir { 0 } else { n.links - 1 };
        self.detach(entry, dir, now);
        Ok(())
    }

    /// Check all fallible preconditions before changing the tree.
    pub fn apply(&mut self, change: Change, now: u64) -> Result<Reply> {
        match change {
            Change::Create { entry, dir, mode } => {
                if self.lookup(&entry)?.is_some() {
                    return Err(libc::EEXIST);
                }
                let ino = self.nodes.len() as u64 + 1;
                if ino > INODES {
                    return Err(libc::ENOSPC);
                }
                self.nodes
                    .insert(ino, Node::new(ino, entry.parent, dir, mode, now));
                self.attach(entry, ino, now);
                Ok(Reply::Attr(self.nodes[&ino].attr()))
            }
            Change::Link { ino, entry } => {
                let source = self.node(ino)?;
                if source.links == 0 {
                    // Retained open inodes cannot be brought back by a stale lookup.
                    return Err(libc::ENOENT);
                }
                if source.dir {
                    return Err(libc::EPERM);
                }
                if self.lookup(&entry)?.is_some() {
                    return Err(libc::EEXIST);
                }
                if self.extra_links() >= EXTRA_LINKS {
                    return Err(libc::ENOSPC);
                }
                self.nodes.get_mut(&ino).unwrap().links += 1;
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
                self.nodes.get_mut(&ino).unwrap().data.write(start, &data);
                Ok(Reply::Done)
            }
            Change::Punch {
                ino,
                offset,
                length,
            } => {
                let n = self.nodes.get_mut(&ino).ok_or(libc::ENOENT)?;
                if n.dir {
                    return Err(libc::EISDIR);
                }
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
                let n = self.nodes.get_mut(&ino).ok_or(libc::ENOENT)?;
                if let Some(mode) = mode {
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
                let dir = self.nodes[&ino].dir;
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
fn checkpoint_rejects_wrong_link_counts_and_directory_aliases() {
    let mut tree = Tree::new();
    let entry = |name: u8| Entry {
        parent: ROOT,
        name: vec![name],
    };
    for (ino, dir) in [(2, false), (3, true)] {
        tree.nodes.insert(ino, Node::new(ino, ROOT, dir, 0o700, 1));
        tree.attach(entry(ino as u8), ino, 1);
    }
    assert!(tree.valid());
    tree.attach(entry(b'f'), 2, 2);
    assert!(!tree.valid()); // Two names, one recorded link.
    tree.nodes.get_mut(&2).unwrap().links = 3;
    assert!(!tree.valid());
    tree.nodes.get_mut(&2).unwrap().links = 2;
    assert!(tree.valid());
    tree.attach(entry(b'd'), 3, 3);
    assert!(!tree.valid());
}
